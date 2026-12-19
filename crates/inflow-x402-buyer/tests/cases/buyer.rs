use http::{HeaderMap, Method};
use inflow_core::{Transport, TransportError, TransportRequest, TransportResponse};
use inflow_x402_buyer::*;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Platform {
    responses: Mutex<VecDeque<(u16, Value)>>,
    requests: Mutex<Vec<TransportRequest>>,
    cancel_balances: Option<CancellationToken>,
}

#[tokio::test(start_paused = true)]
async fn payment_status_is_a_read_not_payload_polling_or_replacement() {
    let action = json!({"status":"PENDING","transactionId":"original","nextAction":{"type":"authenticate_card","url":"https://bank.example"}});
    let (buyer, platform) = setup(vec![
        (200, action.clone()),
        (503, json!({})),
        (200, json!({"status":"SETTLED"})),
    ])
    .await;
    let token = CancellationToken::new();
    assert_eq!(
        buyer
            .get_payment_status("original", PaymentStatusOptions::default(), &token)
            .await
            .unwrap(),
        action
    );
    assert_eq!(
        buyer
            .get_payment_status("original", PaymentStatusOptions { retries: 1 }, &token)
            .await
            .unwrap()["status"],
        "SETTLED"
    );
    let requests = platform.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(
        requests
            .iter()
            .skip(1)
            .all(|r| r.method == Method::GET && r.url.ends_with("/v1/transactions/original"))
    );
}
impl Transport for Platform {
    fn send(
        &self,
        request: TransportRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TransportResponse, TransportError>> + Send + '_>> {
        if request.url.ends_with("/v1/balances")
            && let Some(token) = &self.cancel_balances
        {
            token.cancel();
        }
        self.requests.lock().unwrap().push(request);
        let (status, body) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected platform call");
        Box::pin(async move {
            Ok(TransportResponse {
                status,
                body: body.to_string().into_bytes(),
                headers: HeaderMap::new(),
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn input_failures_do_not_create_payments_and_read_failures_do_not_erase_capabilities() {
    let (buyer, platform) = setup(vec![(200, json!({})), (204, Value::Null)]).await;
    let token = CancellationToken::new();
    assert!(buyer.refresh_supported(&token).await.is_err());
    assert!(
        buyer
            .supports(&required().accepts[0], &token)
            .await
            .unwrap()
    );
    let malformed: OriginalJson = serde_json::from_value(json!({"scheme":"balance"})).unwrap();
    assert!(buyer.supports(&malformed, &token).await.is_err());
    assert!(
        buyer
            .prepare(&malformed, &required(), SignOptions::default(), &token)
            .await
            .is_err()
    );
    let mut r = required();
    r.accepts = vec![malformed];
    assert!(buyer.select(&r, &token).await.is_err());
    r.accepts.clear();
    assert!(buyer.select(&r, &token).await.unwrap().is_none());
    let mut other: Value = serde_json::to_value(required()).unwrap();
    other["accepts"][0]["extra"]["assetTransferMethod"] = json!("permit2");
    let other: PaymentRequired<OriginalJson> = serde_json::from_value(other).unwrap();
    assert_eq!(
        buyer
            .prepare(&other.accepts[0], &other, SignOptions::default(), &token)
            .await
            .err()
            .unwrap()
            .code,
        "X402_ADAPTER_ROUTING_ERROR"
    );
    let r = required();
    assert_eq!(
        buyer
            .prepare(
                &r.accepts[0],
                &r,
                SignOptions {
                    payment_id: Some("short".into()),
                    ..Default::default()
                },
                &token
            )
            .await
            .err()
            .unwrap()
            .code,
        "X402_PAYMENT_ID_FORMAT"
    );
    buyer.cancel_approval("manual").await.unwrap();
    assert!(buyer.cancel_approval("..").await.is_err());
    token.cancel();
    assert!(buyer.supported(&token).await.is_err());
    assert_eq!(
        buyer
            .supports(&r.accepts[0], &token)
            .await
            .unwrap_err()
            .code,
        "X402_APPROVAL_CANCELLED"
    );
    assert_eq!(
        buyer.select(&r, &token).await.unwrap_err().code,
        "X402_APPROVAL_CANCELLED"
    );
    assert_eq!(
        buyer
            .prepare(&r.accepts[0], &r, SignOptions::default(), &token)
            .await
            .err()
            .unwrap()
            .code,
        "X402_APPROVAL_CANCELLED"
    );
    assert_eq!(
        buyer
            .sign(
                &r.accepts[0],
                &r,
                SignOptions::default(),
                WaitOptions::default(),
                &token
            )
            .await
            .err()
            .unwrap()
            .code,
        "X402_APPROVAL_CANCELLED"
    );
    assert_eq!(platform.requests.lock().unwrap().len(), 3);
    assert!(
        Buyer::new(
            BuyerOptions {
                client: ClientOptions {
                    timeout: Duration::ZERO,
                    ..Default::default()
                },
                ..Default::default()
            },
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn invalid_and_duplicate_balances_follow_node_last_valid_currency_selection() {
    for balances in [
        json!({}),
        json!({"balances":[{"currency":"USDC","available":"bad"},{"currency":"USDT","available":"-1"}]}),
        json!({"balances":[{"currency":"other","available":"10"},{"currency":"USDC","available":"1.x"}]}),
        json!({"balances":[{"currency":"USDC","available":"2"},{"currency":"USDC","available":"0"},{"currency":"USDT","available":"2"}]}),
    ] {
        let expected = if balances["balances"]
            .as_array()
            .is_some_and(|a| a.len() == 3)
        {
            1
        } else {
            0
        };
        let (buyer, _) = setup(vec![(200, balances)]).await;
        let r = required();
        assert_eq!(
            buyer
                .select(&r, &CancellationToken::new())
                .await
                .unwrap()
                .unwrap()
                .0
                .get(),
            r.accepts[expected].0.get()
        );
    }
    for (field, value) in [
        ("amount", json!("bad")),
        ("amount", json!("")),
        ("extra", json!({})),
    ] {
        let (buyer, _) = setup(vec![(
            200,
            json!({"balances":[{"currency":"USDT","available":"2"}]}),
        )])
        .await;
        let mut raw = serde_json::to_value(required()).unwrap();
        raw["accepts"][0][field] = value;
        let r = serde_json::from_value(raw).unwrap();
        assert!(buyer.select(&r, &CancellationToken::new()).await.is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_balance_read_cannot_fall_through_to_signing() {
    let token = CancellationToken::new();
    let platform = Arc::new(Platform {
        cancel_balances: Some(token.clone()),
        responses: Mutex::new(
            vec![
                (
                    200,
                    json!({"kinds":[{"scheme":"balance","network":"inflow:1"}]}),
                ),
                (200, json!({"balances":[]})),
            ]
            .into(),
        ),
        ..Default::default()
    });
    let buyer = Buyer::new(
        BuyerOptions {
            client: ClientOptions {
                transport: Some(platform.clone()),
                ..Default::default()
            },
            ..Default::default()
        },
        &token,
    )
    .await
    .unwrap();
    assert_eq!(
        buyer.select(&required(), &token).await.unwrap_err().code,
        "X402_APPROVAL_CANCELLED"
    );
    assert_eq!(platform.requests.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn malformed_creation_and_poll_errors_cancel_known_approvals_without_recreating() {
    for created in [
        json!({}),
        json!({"approvalId":""}),
        json!({"approvalId":"a"}),
    ] {
        let (buyer, platform) = setup(vec![(200, created.clone()), (204, Value::Null)]).await;
        let r = required();
        assert!(
            buyer
                .prepare(
                    &r.accepts[0],
                    &r,
                    SignOptions::default(),
                    &CancellationToken::new()
                )
                .await
                .is_err()
        );
        tokio::task::yield_now().await;
        assert_eq!(
            platform.requests.lock().unwrap().len(),
            if created["approvalId"] == "a" { 3 } else { 2 }
        );
    }
    let (buyer, platform) = setup(vec![(503, json!({}))]).await;
    let r = required();
    assert!(
        buyer
            .prepare(
                &r.accepts[0],
                &r,
                SignOptions::default(),
                &CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(platform.requests.lock().unwrap().len(), 2);
    let (buyer, platform) = setup(vec![
        (
            200,
            json!({"approvalId":"a","transactionId":"t","approvalStatus":"APPROVED"}),
        ),
        (200, json!({"status":"INITIATED"})),
        (429, json!({})),
        (403, json!({})),
        (204, Value::Null),
    ])
    .await;
    let payment = buyer
        .prepare(
            &r.accepts[0],
            &r,
            SignOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(payment.status().await.unwrap()["status"], "INITIATED");
    assert_eq!(
        payment
            .wait(WaitOptions::default())
            .await
            .err()
            .unwrap()
            .http_status,
        403
    );
    assert_eq!(platform.requests.lock().unwrap().len(), 6);
}

fn required() -> PaymentRequired<OriginalJson> {
    serde_json::from_value(json!({"x402Version":2,"resource":{"url":"https://service.example/data"},"accepts":[
        {"scheme":"balance","network":"inflow:1","asset":"USD","amount":"1000000000000000000","payTo":"seller","maxTimeoutSeconds":60,"extra":{"assetName":"USDC"}},
        {"scheme":"balance","network":"inflow:1","asset":"USD","amount":"1000000000000000000","payTo":"seller","maxTimeoutSeconds":60,"extra":{"assetName":"USDT"}}
    ]})).unwrap()
}

#[tokio::test]
async fn gateway_is_never_managed_or_prepared_regardless_of_timeout() {
    let (buyer, platform) = setup(vec![]).await;
    let token = CancellationToken::new();
    for timeout in [300, 3600, 604900] {
        let mut value = serde_json::to_value(required()).unwrap();
        value["accepts"][0]["extra"]["name"] = json!("GatewayWalletBatched");
        value["accepts"][0]["maxTimeoutSeconds"] = json!(timeout);
        let mut r: PaymentRequired<OriginalJson> = serde_json::from_value(value).unwrap();
        assert!(!buyer.supports(&r.accepts[0], &token).await.unwrap());
        assert_eq!(
            buyer.select(&r, &token).await.unwrap().unwrap().0.get(),
            r.accepts[1].0.get()
        );
        r.accepts.truncate(1);
        assert!(buyer.select(&r, &token).await.unwrap().is_none());
        let error = buyer
            .prepare(&r.accepts[0], &r, SignOptions::default(), &token)
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "X402_ADAPTER_ROUTING_ERROR");
        assert_eq!(
            error.message,
            "Circle Gateway payments are not supported by InFlow."
        );
        let error = HttpBuyer::new(Some(buyer.clone()))
            .unwrap()
            .payment(&r, SignOptions::default(), WaitOptions::default(), &token)
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "X402_NO_MATCH");
    }
    assert_eq!(platform.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gateway_detection_only_matches_exact_extra_name() {
    let (buyer, platform) = setup(vec![]).await;
    for extra in [
        json!(null),
        json!({}),
        json!({"name":"USD Coin"}),
        json!({"name":"gatewaywalletbatched"}),
        json!({"assetName":"GatewayWalletBatched"}),
        json!({"name":{"value":"GatewayWalletBatched"}}),
    ] {
        let mut value = serde_json::to_value(required()).unwrap();
        if extra.is_null() {
            value["accepts"][0].as_object_mut().unwrap().remove("extra");
        } else {
            value["accepts"][0]["extra"] = extra;
        }
        let r: PaymentRequired<OriginalJson> = serde_json::from_value(value).unwrap();
        assert!(
            buyer
                .supports(&r.accepts[0], &CancellationToken::new())
                .await
                .unwrap()
        );
    }
    assert_eq!(platform.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mixed_gateway_and_managed_offer_creates_only_ordinary_payment() {
    let (buyer, platform) = setup(vec![
        (
            200,
            json!({"transactionId":"tx","approvalId":"approval","approvalStatus":"APPROVED"}),
        ),
        (
            200,
            json!({"encodedPayload":"signed", "paymentPayload":{"payload":{"transactionId":"tx"}}}),
        ),
    ])
    .await;
    let mut value = serde_json::to_value(required()).unwrap();
    value["accepts"][0]["extra"]["name"] = json!("GatewayWalletBatched");
    let r: PaymentRequired<OriginalJson> = serde_json::from_value(value.clone()).unwrap();
    let result = HttpBuyer::new(Some(buyer))
        .unwrap()
        .payment(
            &r,
            SignOptions::default(),
            WaitOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.transaction_id.as_deref(), Some("tx"));
    assert_eq!(serde_json::to_value(&r).unwrap(), value);
    let requests = platform.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body["accept"], value["accepts"][1]);
}

async fn setup(responses: Vec<(u16, Value)>) -> (Buyer, Arc<Platform>) {
    let platform = Arc::new(Platform {
        responses: Mutex::new(
            [(
                200,
                json!({"kinds":[{"scheme":"balance","network":"inflow:1"}]}),
            )]
            .into_iter()
            .chain(responses)
            .collect(),
        ),
        ..Default::default()
    });
    let buyer = Buyer::new(
        BuyerOptions {
            client: ClientOptions {
                authentication: Authentication::ApiKey("platform-only".into()),
                transport: Some(platform.clone()),
                ..Default::default()
            },
            ..Default::default()
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    (buyer, platform)
}

#[tokio::test(start_paused = true)]
async fn fresh_balances_prefer_affordable_asset_without_mutating_offers() {
    let (buyer, platform) = setup(vec![
        (200,json!({"balances":[{"currency":"USDC","available":"0"},{"currency":"USDT","available":"1.0000000000000000009"}]})),
        (200,json!({"balances":[{"currency":"USDC","available":"2"},{"currency":"USDT","available":"0"}]})),
        (403,json!({})),
    ]).await;
    let required = required();
    let original = serde_json::to_value(&required).unwrap();
    let token = CancellationToken::new();
    assert_eq!(
        buyer
            .select(&required, &token)
            .await
            .unwrap()
            .unwrap()
            .0
            .get(),
        required.accepts[1].0.get()
    );
    assert_eq!(
        buyer
            .select(&required, &token)
            .await
            .unwrap()
            .unwrap()
            .0
            .get(),
        required.accepts[0].0.get()
    );
    assert_eq!(
        buyer
            .select(&required, &token)
            .await
            .unwrap()
            .unwrap()
            .0
            .get(),
        required.accepts[0].0.get()
    );
    assert_eq!(serde_json::to_value(required).unwrap(), original);
    assert_eq!(platform.requests.lock().unwrap().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn capabilities_refresh_and_failed_refresh_preserves_snapshot() {
    let (buyer, platform) = setup(vec![
        (200, json!({"kinds":[]})),
        (403, json!({})),
        (
            200,
            json!({"kinds":[{"scheme":"balance","network":"inflow:1"}]}),
        ),
    ])
    .await;
    let token = CancellationToken::new();
    assert!(
        buyer
            .supports(&required().accepts[0], &token)
            .await
            .unwrap()
    );
    buyer.refresh_supported(&token).await.unwrap();
    assert!(
        !buyer
            .supports(&required().accepts[0], &token)
            .await
            .unwrap()
    );
    assert!(buyer.refresh_supported(&token).await.is_err());
    assert!(
        !buyer
            .supports(&required().accepts[0], &token)
            .await
            .unwrap()
    );
    tokio::time::advance(Duration::from_secs(3600)).await;
    assert!(
        buyer
            .supports(&required().accepts[0], &token)
            .await
            .unwrap()
    );
    assert_eq!(platform.requests.lock().unwrap().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn creation_polling_and_completion_preserve_server_payload() {
    let payload = json!({"x402Version":2,"payload":{"transactionId":"signed"},"accepted":{},"extensions":{"unknown":1}});
    let encoded = inflow_x402::encode(&payload);
    let (buyer,platform)=setup(vec![
        (200,json!({"approvalId":"approval","transactionId":"transaction","approvalStatus":"PENDING"})),
        (503,json!({})),
        (200,json!({"status":"COMPLETED"})),
        (200,json!({"status":"COMPLETED","encodedPayload":encoded,"paymentPayload":payload})),
    ]).await;
    let required = required();
    let options = SignOptions {
        payment_id: Some("pay_0123456789abcdef".into()),
        transaction_fields:
            json!({"serviceId":"service","accept":"override","resource":"override","x402Version":1})
                .as_object()
                .unwrap()
                .clone(),
    };
    let payment = buyer
        .prepare(
            &required.accepts[0],
            &required,
            options,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(payment.approval_id(), "approval");
    assert_eq!(payment.transaction_id(), "transaction");
    let signed = payment.wait(WaitOptions::default()).await.unwrap();
    assert_eq!(signed.encoded_payload, encoded);
    assert_eq!(signed.payment_payload, payload);
    tokio::task::yield_now().await;
    let requests = platform.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[1].method, Method::POST);
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(body["accept"].is_object());
    assert_eq!(body["x402Version"], 2);
    assert_eq!(body["remotePaymentId"], "pay_0123456789abcdef");
    assert_eq!(body["serviceId"], "service");
}

#[tokio::test]
async fn instrument_selection_is_scoped_and_does_not_retry_rejected_cards() {
    for (scheme, selected, extension, expected) in [
        (
            "instrument",
            Some("selected"),
            Some("extension"),
            Some("selected"),
        ),
        ("instrument", None, None, None),
        ("instrument", None, Some("extension"), Some("extension")),
        ("balance", Some("selected"), None, None),
        ("exact", Some("selected"), None, None),
    ] {
        let platform = Arc::new(Platform {
            responses: Mutex::new(
                vec![
                    (
                        200,
                        json!({"kinds":[{"scheme":scheme,"network":"inflow:1"}]}),
                    ),
                    (400, json!({"code":"INSTRUMENT_NOT_FOUND"})),
                ]
                .into(),
            ),
            ..Default::default()
        });
        let buyer = Buyer::new(
            BuyerOptions {
                client: ClientOptions {
                    transport: Some(platform.clone()),
                    ..Default::default()
                },
                instrument_id: selected.map(str::to_owned),
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let mut required: Value = serde_json::to_value(required()).unwrap();
        required["accepts"][0]["scheme"] = json!(scheme);
        let required: PaymentRequired<OriginalJson> = serde_json::from_value(required).unwrap();
        let original = required.accepts[0].0.get().to_owned();
        let mut options = SignOptions::default();
        if let Some(id) = extension {
            options
                .transaction_fields
                .insert("instrumentId".into(), json!(id));
        }
        assert!(
            buyer
                .prepare(
                    &required.accepts[0],
                    &required,
                    options,
                    &CancellationToken::new()
                )
                .await
                .is_err()
        );
        assert_eq!(required.accepts[0].0.get(), original);
        let requests = platform.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(body["instrumentId"].as_str(), expected);
        assert!(body["accept"].get("instrumentId").is_none());
    }
}

#[tokio::test]
async fn instrument_http_payment_selects_the_card_and_preserves_the_paid_retry() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/report", listener.local_addr().unwrap());
    let mut required = serde_json::to_value(required()).unwrap();
    required["accepts"][0]["scheme"] = json!("instrument");
    required["accepts"][0]["asset"] = json!("USD");
    required["resource"]["url"] = json!(url);
    let payload = json!({"x402Version":2,"accepted":required["accepts"][0],"payload":{"transactionId":"paid"}});
    let encoded = inflow_x402::encode(&payload);
    let expected_header = format!("payment-signature: {encoded}");
    let server = tokio::spawn(async move {
        for paid in [false, true] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut bytes = [0; 1024];
                let n = socket.read(&mut bytes).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&bytes[..n]);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(!request.contains("platform-only"));
            assert_eq!(request.contains(&expected_header), paid);
            let reply = if paid {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
            } else {
                format!(
                    "HTTP/1.1 402 Payment Required\r\nPayment-Required: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    inflow_x402::encode(&required)
                )
            };
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let platform = Arc::new(Platform {
        responses: Mutex::new(
            vec![
                (
                    200,
                    json!({"kinds":[{"scheme":"instrument","network":"inflow:1"}]}),
                ),
                (
                    200,
                    json!({"approvalId":"a","transactionId":"paid","approvalStatus":"APPROVED"}),
                ),
                (
                    200,
                    json!({"status":"COMPLETED","encodedPayload":encoded,"paymentPayload":payload}),
                ),
            ]
            .into(),
        ),
        ..Default::default()
    });
    let token = CancellationToken::new();
    let buyer = Buyer::new(
        BuyerOptions {
            client: ClientOptions {
                authentication: Authentication::ApiKey("platform-only".into()),
                transport: Some(platform.clone()),
                ..Default::default()
            },
            prefer: vec!["instrument".into()],
            instrument_id: Some("chosen-card".into()),
        },
        &token,
    )
    .await
    .unwrap();
    let response = HttpBuyer::new(Some(buyer))
        .unwrap()
        .execute(
            reqwest::Client::new().get(url).build().unwrap(),
            SignOptions::default(),
            WaitOptions::default(),
            &token,
        )
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    server.await.unwrap();
    let requests = platform.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let creation: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(creation["instrumentId"], "chosen-card");
}

#[tokio::test(start_paused = true)]
async fn failure_timeout_cancel_and_drop_cleanup_without_retrying_creation() {
    for status in ["DECLINED", "EXPIRED", "GENERAL_ERROR", "INSUFFICIENT_FUNDS"] {
        let (buyer, platform) = setup(vec![
            (200, json!({"approvalId":"a","transactionId":"t"})),
            (200, json!({"status":status})),
            (204, Value::Null),
        ])
        .await;
        let required = required();
        let error = buyer
            .sign(
                &required.accepts[0],
                &required,
                SignOptions::default(),
                WaitOptions::default(),
                &CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "X402_APPROVAL_FAILED");
        assert_eq!(error.body["status"], status);
        tokio::task::yield_now().await;
        assert_eq!(platform.requests.lock().unwrap().len(), 4);
    }
    for mode in 0..3 {
        let (buyer, platform) = setup(vec![
            (200, json!({"approvalId":"a","transactionId":"t"})),
            (204, Value::Null),
        ])
        .await;
        let required = required();
        let payment = buyer
            .prepare(
                &required.accepts[0],
                &required,
                SignOptions::default(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        if mode == 0 {
            payment.cancel().await.unwrap();
            payment.cancel().await.unwrap();
        } else if mode == 1 {
            payment.cancellation().cancel();
            assert_eq!(
                payment
                    .wait(WaitOptions::default())
                    .await
                    .err()
                    .unwrap()
                    .code,
                "X402_APPROVAL_CANCELLED"
            );
        } else {
            drop(payment);
        }
        tokio::task::yield_now().await;
        assert_eq!(platform.requests.lock().unwrap().len(), 3);
    }
    let (buyer, platform) = setup(vec![
        (200, json!({"approvalId":"a","transactionId":"t"})),
        (200, json!({"status":"INITIATED"})),
        (204, Value::Null),
    ])
    .await;
    let required = required();
    let error = buyer
        .sign(
            &required.accepts[0],
            &required,
            SignOptions::default(),
            WaitOptions {
                timeout: Duration::from_secs(1),
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "X402_APPROVAL_TIMEOUT");
    assert_eq!(platform.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn automatic_http_uses_affordable_asset_and_retains_request_without_leaking_platform_key() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/resource?q=search",
        listener.local_addr().unwrap()
    );
    let mut required = required();
    required.resource.as_mut().unwrap().url = url.clone();
    let challenge = inflow_x402::encode(&serde_json::to_value(&required).unwrap());
    let signed = json!({"x402Version":2,"accepted":{},"payload":{"transactionId":"signed"}});
    let signature = inflow_x402::encode(&signed);
    let expected = signature.clone();
    let server = tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut bytes = [0; 2048];
            while !request.windows(4).any(|w| w == b"\r\n\r\n")
                || !request.ends_with(b"search body")
            {
                let size = socket.read(&mut bytes).await.unwrap();
                assert!(size > 0);
                request.extend_from_slice(&bytes[..size]);
            }
            let text = String::from_utf8(request).unwrap();
            assert!(text.starts_with("POST /resource?q=search HTTP/1.1"));
            assert!(text.contains("authorization: Bearer service-only"));
            assert!(!text.contains("platform-only"));
            if attempt == 0 {
                assert!(!text.contains("payment-signature:"));
                socket.write_all(format!("HTTP/1.1 402 Payment Required\r\nPayment-Required: {challenge}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            } else {
                assert!(text.contains(&format!("payment-signature: {expected}")));
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
                    .unwrap();
            }
        }
    });
    let (buyer, platform) = setup(vec![
        (200,json!({"balances":[{"currency":"USDC","available":"0"},{"currency":"USDT","available":"10"}]})),
        (200,json!({"approvalId":"a","transactionId":"t"})),
        (200,json!({"status":"COMPLETED","encodedPayload":signature,"paymentPayload":signed})),
    ]).await;
    let http = HttpBuyer::new(Some(buyer)).unwrap();
    let request = reqwest::Client::new()
        .post(url)
        .bearer_auth("service-only")
        .body("search body")
        .build()
        .unwrap();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        http.execute(
            request,
            SignOptions::default(),
            WaitOptions::default(),
            &CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    server.await.unwrap();
    let requests = platform.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let created: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(created["accept"]["extra"]["assetName"], "USDT");
    assert!(
        requests
            .iter()
            .all(|request| request.headers["x-api-key"] == "platform-only")
    );
}

#[tokio::test]
async fn streaming_request_is_rejected_before_platform_or_merchant_payment_work() {
    let (buyer, platform) = setup(vec![]).await;
    let http = HttpBuyer::new(Some(buyer)).unwrap();
    let body = reqwest::Body::wrap_stream(futures_util::stream::once(async {
        Ok::<_, std::io::Error>("stream")
    }));
    let request = reqwest::Client::new()
        .post("http://127.0.0.1:1/")
        .body(body)
        .build()
        .unwrap();
    let error = http
        .execute(
            request,
            SignOptions::default(),
            WaitOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "X402_REQUEST_NOT_REPLAYABLE");
    assert_eq!(platform.requests.lock().unwrap().len(), 1); // Constructor capability lookup only.
}

#[tokio::test]
async fn invalid_hosted_header_and_failed_approval_never_send_paid_retry() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    for failed_approval in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let challenge = inflow_x402::encode(&serde_json::to_value(required()).unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let mut received = Vec::new();
            while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                let size = socket.read(&mut buf).await.unwrap();
                assert!(size > 0);
                received.extend_from_slice(&buf[..size]);
            }
            socket.write_all(format!("HTTP/1.1 402 Payment Required\r\nPayment-Required: {challenge}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        });
        let mut responses = vec![
            (200, json!({"balances":[]})),
            (200, json!({"approvalId":"a","transactionId":"t"})),
        ];
        if failed_approval {
            responses.extend([(200, json!({"status":"DECLINED"})), (204, Value::Null)]);
        } else {
            responses.push((
                200,
                json!({"encodedPayload":"invalid\nheader","paymentPayload":{}}),
            ));
        }
        let (buyer, platform) = setup(responses).await;
        let http = HttpBuyer::new(Some(buyer)).unwrap();
        let request = reqwest::Client::new().get(url).build().unwrap();
        let error = http
            .execute(
                request,
                SignOptions::default(),
                WaitOptions::default(),
                &CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.code,
            if failed_approval {
                "X402_APPROVAL_FAILED"
            } else {
                "X402_INVALID_PAYMENT"
            }
        );
        server.await.unwrap();
        assert_eq!(
            platform.requests.lock().unwrap().len(),
            if failed_approval { 5 } else { 4 }
        );
    }
}

#[tokio::test]
async fn single_offer_skips_balance_read_and_malformed_offer_does_not_fall_through() {
    let (buyer, platform) = setup(vec![]).await;
    let token = CancellationToken::new();
    let mut r = required();
    r.accepts.truncate(1);
    assert!(buyer.select(&r, &token).await.unwrap().is_some());
    assert_eq!(platform.requests.lock().unwrap().len(), 1);
    r.accepts = vec![serde_json::from_value(json!({})).unwrap()];
    let http = HttpBuyer::new(Some(buyer)).unwrap();
    assert_eq!(
        http.payment(&r, SignOptions::default(), WaitOptions::default(), &token)
            .await
            .err()
            .unwrap()
            .code,
        "X402_INVALID_PAYMENT"
    );
    assert_eq!(platform.requests.lock().unwrap().len(), 1);
    let platform = Arc::new(Platform {
        responses: Mutex::new(vec![(200, json!({}))].into()),
        ..Default::default()
    });
    assert!(
        Buyer::new(
            BuyerOptions {
                client: ClientOptions {
                    transport: Some(platform),
                    ..Default::default()
                },
                ..Default::default()
            },
            &token
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn decimal_balance_boundaries_do_not_promote_an_unaffordable_offer() {
    for value in ["1.", "-0", "-2", "0.999999999999999999", "0.1", " 2.0 "] {
        let (buyer,_)=setup(vec![(200,json!({"balances":[{"currency":"USDC","available":value},{"currency":"USDT","available":"1"}]}))]).await;
        let r = required();
        let selected = buyer
            .select(&r, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        let expected = if value == " 2.0 " { 0 } else { 1 };
        assert_eq!(selected.0.get(), r.accepts[expected].0.get());
    }
}

pub(super) fn solana_offer() -> Value {
    json!({"scheme":"exact","network":"solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1",
        "amount":"1000","asset":"4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU",
        "payTo":"So11111111111111111111111111111111111111112","maxTimeoutSeconds":60,
        "extra":{"transactionVersions":[0,1],"feePayer":"11111111111111111111111111111111",
        "splits":[{"payTo":"Vote111111111111111111111111111111111111111","amount":"200","memo":"first"},
                  {"payTo":"Stake11111111111111111111111111111111111111","amount":"799","ataCreationRequired":false}]}})
}

pub(super) fn solana_required(offers: Vec<Value>) -> PaymentRequired<OriginalJson> {
    serde_json::from_value(
        json!({"x402Version":2,"resource":{"url":"https://merchant.example"},"accepts":offers}),
    )
    .unwrap()
}

#[tokio::test]
async fn managed_solana_split_preserves_gross_and_ordered_distribution() {
    let offer = solana_offer();
    let mut invalid = offer.clone();
    invalid["extra"]["splits"][1]["amount"] = json!("800");
    let r = solana_required(vec![invalid, offer.clone()]);
    let caps = json!({"kinds":[{"x402Version":2,"scheme":"exact","network":offer["network"],"extra":{"maxSplits":2}}]});
    let (buyer, platform) = setup(vec![
        (200, caps),
        (
            200,
            json!({"transactionId":"tx","approvalId":"approval","approvalStatus":"APPROVED"}),
        ),
        (
            200,
            json!({"encodedPayload":"signed","paymentPayload":{"payload":{"transactionId":"tx"}}}),
        ),
    ])
    .await;
    let token = CancellationToken::new();
    buyer.refresh_supported(&token).await.unwrap();
    let payment = HttpBuyer::new(Some(buyer))
        .unwrap()
        .payment(&r, SignOptions::default(), WaitOptions::default(), &token)
        .await
        .unwrap();
    assert_eq!(payment.transaction_id.as_deref(), Some("tx"));
    let requests = platform.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(body["accept"], offer);
}

#[tokio::test]
async fn solana_split_limits_and_invalid_terms_stop_before_approval() {
    let offer = solana_offer();
    let token = CancellationToken::new();
    let (buyer, platform) = setup(vec![]).await;
    let r = solana_required(vec![offer.clone()]);
    for (version, extra, allowed) in [
        (2, json!({}), false),
        (2, json!({"maxSplits":0}), false),
        (2, json!({"maxSplits":1}), false),
        (2, json!({"maxSplits":"2"}), false),
        (1, json!({"maxSplits":2}), false),
        (2, json!({"maxSplits":10}), true),
    ] {
        let kind = json!({"x402Version":version,"scheme":"exact","network":offer["network"],"extra":extra});
        platform
            .responses
            .lock()
            .unwrap()
            .push_back((200, json!({"kinds":[kind]})));
        buyer.refresh_supported(&token).await.unwrap();
        assert_eq!(
            buyer.supports(&r.accepts[0], &token).await.unwrap(),
            allowed
        );
        if !allowed {
            assert!(buyer.select(&r, &token).await.unwrap().is_none());
            assert_eq!(
                buyer
                    .sign(
                        &r.accepts[0],
                        &r,
                        SignOptions::default(),
                        WaitOptions::default(),
                        &token
                    )
                    .await
                    .err()
                    .unwrap()
                    .code,
                "X402_ADAPTER_ROUTING_ERROR"
            );
        }
    }
    let mut boundary = offer.clone();
    let legs: Vec<_> = (1..=9)
        .map(|i| {
            let mut address = [0u8; 44];
            let len = five8::encode_32(&[i; 32], &mut address);
            json!({"payTo":std::str::from_utf8(&address[..len as usize]).unwrap(),"amount":"1"})
        })
        .collect();
    for n in [0, 8, 9] {
        boundary["extra"]["splits"] = json!(legs[..n]);
        assert_eq!(
            buyer
                .supports(&solana_required(vec![boundary.clone()]).accepts[0], &token)
                .await
                .unwrap(),
            n <= 8
        );
    }
    let mut plain = offer.clone();
    plain["extra"].as_object_mut().unwrap().remove("splits");
    assert!(
        buyer
            .supports(&solana_required(vec![plain.clone()]).accepts[0], &token)
            .await
            .unwrap()
    );
    plain["extra"]["ataCreationRequired"] = json!(true);
    assert!(
        !buyer
            .supports(&solana_required(vec![plain]).accepts[0], &token)
            .await
            .unwrap()
    );
    for (path, value) in [
        ("/extra/splits/1/payTo", json!(1)),
        ("/amount", json!("18446744073709551616")),
        ("/extra/splits", Value::Null),
        ("/extra/splits/1/ataCreationRequired", json!(true)),
        ("/extra/splits/0/memo", json!("a".repeat(567))),
        ("/extra/splits/0/memo", json!(1)),
        ("/extra/splits/0/payTo", json!("invalid")),
        ("/extra/splits/0/payTo", offer["payTo"].clone()),
        (
            "/extra/splits/0/payTo",
            offer["extra"]["splits"][1]["payTo"].clone(),
        ),
        ("/extra/splits/0/amount", json!("0")),
        ("/extra/splits/0/amount", json!("+1")),
        ("/extra/splits/0/amount", json!(1)),
        ("/extra/splits/0/amount", json!("201")),
        ("/extra/splits/0/amount", json!("202")),
    ] {
        let mut bad = offer.clone();
        *bad.pointer_mut(path).expect(path) = value;
        let req = solana_required(vec![bad]);
        assert!(
            !buyer
                .supports(&req.accepts[0], &token)
                .await
                .unwrap_or(false),
            "{path}"
        );
    }
    assert_eq!(platform.requests.lock().unwrap().len(), 7);
}
