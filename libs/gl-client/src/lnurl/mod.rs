pub mod models;
pub mod pay;
pub mod utils;
pub mod withdraw;

use self::models::{LnUrlHttpClient, PayRequestResponse, WithdrawRequestResponse};
use self::utils::parse_lnurl;
use crate::node::ClnClient;
use crate::pb::cln::{amount_or_any, Amount, AmountOrAny};
use anyhow::{anyhow, Result};
use models::LnUrlHttpClearnetClient;

/// Result of resolving an LNURL endpoint via HTTP.
pub enum LnUrlResponse {
    Pay(PayRequestResponse),
    Withdraw(WithdrawRequestResponse),
}

pub struct LNURL<T: LnUrlHttpClient> {
    http_client: T,
}

impl<T: LnUrlHttpClient> LNURL<T> {
    pub fn new(http_client: T) -> Self {
        LNURL { http_client }
    }

    pub fn new_with_clearnet_client() -> LNURL<LnUrlHttpClearnetClient> {
        let http_client = LnUrlHttpClearnetClient::new();
        LNURL { http_client }
    }

    /// Resolve an LNURL to its endpoint data with a single HTTP GET.
    ///
    /// Decodes the bech32, fetches the URL, inspects the `tag` field,
    /// and returns the appropriate typed response.
    pub async fn resolve(&self, url: &str) -> Result<LnUrlResponse> {
        let json = self.http_client.get_json(url).await?;

        let tag = json
            .get("tag")
            .and_then(|t| t.as_str())
            .unwrap_or("");

        match tag {
            "payRequest" => {
                let response: PayRequestResponse = serde_json::from_value(json)
                    .map_err(|e| anyhow!("Failed to parse payRequest response: {}", e))?;
                Ok(LnUrlResponse::Pay(response))
            }
            "withdrawRequest" => {
                let response: WithdrawRequestResponse = serde_json::from_value(json)
                    .map_err(|e| anyhow!("Failed to parse withdrawRequest response: {}", e))?;
                Ok(LnUrlResponse::Withdraw(response))
            }
            _ => Err(anyhow!(
                "Unknown LNURL tag: '{}'. Expected 'payRequest' or 'withdrawRequest'.",
                tag
            )),
        }
    }

    pub async fn pay(
        &self,
        lnurl: &str,
        amount_msats: u64,
        node: &mut ClnClient,
    ) -> Result<tonic::Response<crate::pb::cln::PayResponse>> {
        let (invoice, _success_action) =
            pay::resolve_lnurl_to_invoice(&self.http_client, lnurl, amount_msats, None).await?;

        node.pay(crate::pb::cln::PayRequest {
            bolt11: invoice,
            ..Default::default()
        })
        .await
        .map_err(|e| anyhow!(e))
    }

    pub async fn withdraw(
        &self,
        lnurl: &str,
        amount_msats: u64,
        node: &mut ClnClient,
    ) -> Result<()> {
        let url = parse_lnurl(lnurl)?;
        let withdrawal_request_response =
            withdraw::parse_withdraw_request_response_from_url(&url);

        let withdrawal_request_response = match withdrawal_request_response {
            Some(w) => w,
            None => {
                self.http_client
                    .get_withdrawal_request_response(&url)
                    .await?
            }
        };

        let amount = AmountOrAny {
            value: Some(amount_or_any::Value::Amount(Amount { msat: amount_msats })),
        };
        let invoice = node
            .invoice(crate::pb::cln::InvoiceRequest {
                amount_msat: Some(amount),
                description: withdrawal_request_response.default_description.clone(),
                ..Default::default()
            })
            .await
            .map_err(|e| anyhow!(e))?
            .into_inner();

        let callback_url =
            withdrawal_request_response.build_callback_url(&invoice.bolt11)?;

        self.http_client
            .send_invoice_for_withdraw_request(&callback_url)
            .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::models::{MockLnUrlHttpClient, OkResponse};
    use super::*;
    use crate::pb::cln::{node_client::NodeClient, InvoiceRequest, InvoiceResponse};
    use base64::{engine::general_purpose, Engine as _};
    use futures::future::BoxFuture;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use tonic::transport::{server::TcpIncoming, Body, Channel, Server};
    use tower::Layer;

    /// Answers every call with the same invoice.
    #[derive(Clone)]
    struct Node;

    impl tower::Service<http::Request<Body>> for Node {
        type Response = http::Response<tonic::body::BoxBody>;
        type Error = Infallible;
        type Future = BoxFuture<'static, Result<Self::Response, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<Body>) -> Self::Future {
            Box::pin(async move {
                let invoice = tower::service_fn(|_: tonic::Request<InvoiceRequest>| async {
                    Ok::<_, tonic::Status>(tonic::Response::new(InvoiceResponse {
                        bolt11: "lnbc1invoice".into(),
                        ..Default::default()
                    }))
                });
                let codec = tonic::codec::ProstCodec::<InvoiceResponse, InvoiceRequest>::default();
                Ok(tonic::server::Grpc::new(codec)
                    .unary(invoice, request)
                    .await)
            })
        }
    }

    impl tonic::server::NamedService for Node {
        const NAME: &'static str = "cln.Node";
    }

    async fn node_client() -> ClnClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let incoming = TcpIncoming::from_listener(listener, true, None).unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(Node)
                .serve_with_incoming(incoming),
        );

        let key = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &ring::rand::SystemRandom::new(),
        )
        .unwrap();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            general_purpose::STANDARD.encode(key.as_ref())
        );
        let channel = Channel::from_shared(format!("http://{address}"))
            .unwrap()
            .connect_lazy();
        let service = crate::node::service::AuthLayer::new(pem.into_bytes(), "rune".into())
            .unwrap()
            .layer(channel);
        NodeClient::new(service)
    }

    /// Run a withdrawal against a service answering the callback with
    /// `response`. Also returns whether the callback request was awaited.
    async fn withdraw(response: Result<OkResponse>) -> (Result<()>, bool) {
        let lnurl = utils::lnurl_encode(
            "https://service.com/withdraw?tag=withdraw&callback=https://service.com/cb&k1=42\
             &minWithdrawable=1&maxWithdrawable=100&defaultDescription=",
        )
        .unwrap();
        let awaited = Arc::new(AtomicBool::new(false));

        let mut http_client = MockLnUrlHttpClient::new();
        let flag = awaited.clone();
        http_client
            .expect_send_invoice_for_withdraw_request()
            .withf(|url| url == "https://service.com/cb?k1=42&pr=lnbc1invoice")
            .times(1)
            .return_once(move |_| {
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                    response
                })
            });

        let result = LNURL::new(http_client)
            .withdraw(&lnurl, 100, &mut node_client().await)
            .await;
        (result, awaited.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn test_withdraw_sends_invoice_to_service() {
        let (result, awaited) = withdraw(Ok(OkResponse {
            status: "OK".into(),
        }))
        .await;
        result.unwrap();
        assert!(awaited, "the invoice was never sent to the service");
    }

    #[tokio::test]
    async fn test_withdraw_returns_service_error() {
        let (result, _) = withdraw(Err(anyhow!("LNURL service error: k1 already used"))).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "LNURL service error: k1 already used"
        );
    }
}
