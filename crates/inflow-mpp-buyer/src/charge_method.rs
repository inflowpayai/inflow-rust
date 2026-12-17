use crate::{
    Buyer, CancellationToken, CardPaymentOptions, Error, MethodLimits, Payment, PaymentChallenge,
    PaymentOptions,
};

/// One explicitly enabled charge method and its caller-selected options.
#[derive(Clone)]
pub enum HttpPaymentMethod {
    Inflow { instrument_id: Option<String> },
    Tempo,
    Card(CardPaymentOptions),
}

impl HttpPaymentMethod {
    fn name(&self) -> &str {
        match self {
            Self::Inflow { .. } => "inflow",
            Self::Tempo => "tempo",
            Self::Card(_) => "card",
        }
    }
}

/// One charge method shared by manual payments and automatic HTTP.
#[derive(Clone)]
pub struct ChargeMethod {
    buyer: Buyer,
    method: HttpPaymentMethod,
    limits: MethodLimits,
}

impl ChargeMethod {
    pub fn inflow(
        buyer: Buyer,
        instrument_id: Option<String>,
        limits: MethodLimits,
    ) -> Result<Self, Error> {
        Self::new(buyer, HttpPaymentMethod::Inflow { instrument_id }, limits)
    }

    pub fn tempo(buyer: Buyer, limits: MethodLimits) -> Result<Self, Error> {
        Self::new(buyer, HttpPaymentMethod::Tempo, limits)
    }

    pub fn card(
        buyer: Buyer,
        options: CardPaymentOptions,
        limits: MethodLimits,
    ) -> Result<Self, Error> {
        Self::new(buyer, HttpPaymentMethod::Card(options), limits)
    }

    pub(crate) fn unrestricted(buyer: Buyer, method: HttpPaymentMethod) -> Self {
        Self {
            buyer,
            method,
            limits: MethodLimits::default(),
        }
    }

    pub(crate) fn new(
        buyer: Buyer,
        method: HttpPaymentMethod,
        limits: MethodLimits,
    ) -> Result<Self, Error> {
        limits.validate(method.name())?;
        Ok(Self {
            buyer,
            method,
            limits,
        })
    }

    /// Replaces or clears the request's instrument without changing its method or limits.
    pub fn with_instrument_id(mut self, instrument_id: Option<String>) -> Result<Self, Error> {
        match &mut self.method {
            HttpPaymentMethod::Inflow {
                instrument_id: current,
            } => *current = instrument_id,
            HttpPaymentMethod::Card(options) => options.instrument_id = instrument_id,
            HttpPaymentMethod::Tempo => {
                return Err(Error::new(
                    "MPP_INVALID_OPTIONS",
                    "Tempo does not accept an instrument selector",
                ));
            }
        }
        Ok(self)
    }

    pub(crate) fn supports(&self, method: &str, intent: &str) -> bool {
        intent == "charge" && method == self.method.name()
    }

    pub(crate) fn check(&self, challenge: &PaymentChallenge) -> Result<(), Error> {
        if !self.supports(challenge.method.as_str(), challenge.intent.as_str()) {
            return Err(Error::new(
                "UNSUPPORTED_MPP_METHOD",
                "expected the configured charge method",
            ));
        }
        self.limits.check(challenge)
    }

    /// Starts one charge. The caller controls approval waiting and cancellation.
    pub async fn prepare(
        &self,
        challenge: &PaymentChallenge,
        cancellation: &CancellationToken,
    ) -> Result<Payment, Error> {
        self.check(challenge)?;
        if cancellation.is_cancelled() {
            return Err(Error::new("MPP_PAYMENT_CANCELLED", "payment cancelled"));
        }
        match &self.method {
            HttpPaymentMethod::Card(options) => {
                self.buyer
                    .prepare_card(challenge, options.clone(), cancellation)
                    .await
            }
            method => {
                let instrument_id = match method {
                    HttpPaymentMethod::Inflow { instrument_id } => instrument_id.clone(),
                    _ => None,
                };
                self.buyer
                    .prepare(
                        challenge,
                        PaymentOptions {
                            instrument_id,
                            subscription_id: None,
                        },
                        cancellation,
                    )
                    .await
            }
        }
    }
}
