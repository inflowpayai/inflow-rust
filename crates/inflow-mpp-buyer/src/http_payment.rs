use crate::{
    Buyer, CancellationToken, ChargeMethod, Error, HttpPaymentMethod, MethodLimits,
    PaymentChallenge, WaitOptions,
};
use mpp::client::spend::{LimitedProvider, SpendingLimits};
use mpp::{
    MppError, PaymentCredential,
    client::{ChargeClient, HttpError, PaymentProvider},
};
use reqwest::{RequestBuilder, Response};
use serde_json::{Value, json};
use std::{future::Future, pin::Pin, sync::Arc};

type ErrorHandler = dyn Fn(&PaymentChallenge, &Error) + Send + Sync;

type Decision = Pin<Box<dyn Future<Output = Result<bool, String>> + Send>>;
type Policy = dyn Fn(PaymentChallenge) -> Decision + Send + Sync;

/// Automatic charge payments using upstream's redirect-disabled HTTP client.
#[derive(Clone)]
pub struct HttpPayment {
    method: ChargeMethod,
    wait: WaitOptions,
    cancellation: CancellationToken,
    on_error: Option<Arc<ErrorHandler>>,
    spending: SpendingLimits,
    on_challenge: Option<Arc<Policy>>,
}

impl HttpPayment {
    pub fn new(buyer: Buyer, method: HttpPaymentMethod) -> Self {
        Self::from_method(ChargeMethod::unrestricted(buyer, method))
    }

    pub fn from_method(method: ChargeMethod) -> Self {
        Self {
            method,
            wait: WaitOptions::default(),
            cancellation: CancellationToken::new(),
            on_error: None,
            spending: SpendingLimits::default(),
            on_challenge: None,
        }
    }

    pub fn new_with_limits(
        buyer: Buyer,
        method: HttpPaymentMethod,
        limits: MethodLimits,
    ) -> Result<Self, Error> {
        ChargeMethod::new(buyer, method, limits).map(Self::from_method)
    }

    pub fn with_instrument_id(mut self, instrument_id: Option<String>) -> Result<Self, Error> {
        self.method = self.method.with_instrument_id(instrument_id)?;
        Ok(self)
    }

    /// Applies upstream integer spending checks to automatic HTTP payments.
    pub fn with_spending_limits(mut self, limits: SpendingLimits) -> Self {
        self.spending = limits;
        self
    }

    /// Reviews the selected offer before contacting InFlow. A refusal or error stops payment.
    pub fn with_on_challenge<F, Fut>(mut self, policy: F) -> Self
    where
        F: Fn(PaymentChallenge) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool, String>> + Send + 'static,
    {
        self.on_challenge = Some(Arc::new(move |challenge| Box::pin(policy(challenge))));
        self
    }

    pub fn with_wait_options(mut self, options: WaitOptions) -> Self {
        self.wait = options;
        self
    }

    /// Cancels credential creation and approval waiting, not resource-response delivery.
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Observes the original InFlow error before conversion to the upstream error type.
    /// The synchronous callback must not block or panic; it does not authorize a retry.
    pub fn with_error_handler(
        mut self,
        handler: impl Fn(&PaymentChallenge, &Error) + Send + Sync + 'static,
    ) -> Self {
        self.on_error = Some(Arc::new(handler));
        self
    }

    /// Requires a request-level Accept-Payment header to authorize automatic payment.
    pub async fn send(
        &self,
        client: &ChargeClient,
        request: RequestBuilder,
    ) -> Result<Response, HttpError> {
        // A rejected paid request must not trigger another approval or resend.
        let provider = LimitedProvider::new(Provider(self), self.spending.clone());
        client
            .send_with_payment_max_retries(request, &provider, 1)
            .await
    }

    async fn credential(&self, challenge: &PaymentChallenge) -> Result<PaymentCredential, Error> {
        if let Some(policy) = &self.on_challenge {
            self.method.check(challenge)?;
            let allowed = tokio::select! {
                biased;
                () = self.cancellation.cancelled() => return Err(Error::new("MPP_PAYMENT_CANCELLED", "payment cancelled")),
                decision = async { policy(challenge.clone()).await } => decision.map_err(|message| Error::new("MPP_POLICY_FAILED", message))?,
            };
            if !allowed {
                return Err(Error::new(
                    "MPP_POLICY_DECLINED",
                    "application declined payment",
                ));
            }
        }
        let payment = self.method.prepare(challenge, &self.cancellation).await?;
        let credential = payment.wait(self.wait).await?;
        if json!(credential.challenge) != json!(challenge) {
            return Err(Error::new(
                "MPP_MALFORMED_CREDENTIAL",
                "payment credential does not match the requested challenge",
            ));
        }
        Ok(PaymentCredential {
            challenge: credential.challenge.to_echo(),
            payload: Value::Object(credential.payload),
            source: credential.source,
        })
    }

    fn report(&self, challenge: &PaymentChallenge, error: Error) -> MppError {
        if let Some(handler) = &self.on_error {
            handler(challenge, &error);
        }
        let mut message = format!("{}: {}", error.code, error.message);
        if let Some(id) = &error.request_id {
            message.push_str(&format!(" (request {id})"));
        }
        if let Some(id) = error.body.get("transactionId").and_then(Value::as_str) {
            message.push_str(&format!(" (transaction {id})"));
        }
        MppError::Http(message)
    }
}

// Keep the native provider private: MCP retries alternative offers after uncertain failures.
// https://github.com/tempoxyz/mpp-rs/issues/727 must be fixed before exposing it to MCP.
// Require a real upstream regression test proving no second payment after a lost response,
// without inventing a blockchain hash or treating a one-time charge as a session.
#[derive(Clone)]
struct Provider<'a>(&'a HttpPayment);

impl PaymentProvider for Provider<'_> {
    fn supports(&self, method: &str, intent: &str) -> bool {
        self.0.method.supports(method, intent)
    }

    fn select_challenge<'a>(
        &self,
        challenges: &[&'a PaymentChallenge],
    ) -> Option<&'a PaymentChallenge> {
        challenges
            .iter()
            .copied()
            .find(|challenge| self.0.method.check(challenge).is_ok())
    }

    async fn pay(&self, challenge: &PaymentChallenge) -> Result<PaymentCredential, MppError> {
        self.0
            .credential(challenge)
            .await
            .map_err(|error| self.0.report(challenge, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientOptions;
    use inflow_mpp::Base64UrlJson;

    #[tokio::test]
    async fn credential_creation_rechecks_limits_without_relying_on_selection() {
        let payment = HttpPayment::new_with_limits(
            Buyer::new(ClientOptions::default()).unwrap(),
            HttpPaymentMethod::Inflow {
                instrument_id: None,
            },
            MethodLimits {
                max_amount: Some("0".into()),
                currencies: Some(vec!["USDC".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        let challenge = PaymentChallenge::new(
            "id",
            "shop",
            "inflow",
            "charge",
            Base64UrlJson::from_value(&json!({"amount":"1","currency":"USDC"})).unwrap(),
        );
        assert_eq!(
            payment.credential(&challenge).await.unwrap_err().code,
            "MPP_PAYMENT_LIMIT"
        );
        assert!(
            HttpPayment::new_with_limits(
                Buyer::new(ClientOptions::default()).unwrap(),
                HttpPaymentMethod::Tempo,
                MethodLimits {
                    max_amount: Some("1".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}
