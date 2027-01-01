use gl_plugin::{pb::TrampolinePayRequest, tramp::trampolinepay};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

fn answer(req: &Value) -> Value {
    let hash = "11".repeat(32);
    let part = |id: u64| {
        json!({
            "id": id,
            "groupid": 1,
            "partid": id,
            "payment_hash": hash,
            "status": "complete",
            "created_at": 1,
            "amount_msat": id * 1000,
            "amount_sent_msat": id * 1000,
            "payment_preimage": hash,
        })
    };
    match req["method"].as_str().unwrap() {
        "decode" => json!({
            "result": {
                "type": "bolt11 invoice",
                "valid": true,
                "payment_hash": hash,
            }
        }),
        "listsendpays" => json!({
            "result": {
                "payments": [
                    {
                        "id": 0,
                        "groupid": 0,
                        "partid": 0,
                        "payment_hash": hash,
                        "status": "failed",
                        "created_at": 1,
                        "amount_msat": 3000,
                        "amount_sent_msat": 3000,
                    },
                    part(1),
                    part(2),
                ]
            }
        }),
        // waitsendpay: partid defaults to 0, as in lightningd/pay.c
        _ => match (
            req["params"]["groupid"].as_u64(),
            req["params"]["partid"].as_u64().unwrap_or(0),
        ) {
            (Some(1), id @ 1..=2) => json!({ "result": part(id) }),
            (_, id) => json!({
                "error": {
                    "code": 208,
                    "message": format!("Never attempted payment part {id} for '{hash}'"),
                }
            }),
        },
    }
}

#[tokio::test]
async fn repeat_of_a_two_part_payment() {
    let path = std::env::temp_dir().join(format!("repeat-pay-two-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = s.read(&mut chunk).await {
            buf.extend_from_slice(&chunk[..n]);
            if let Ok(req) = serde_json::from_slice::<Value>(&buf) {
                buf.clear();
                let mut res = answer(&req);
                res["jsonrpc"] = json!("2.0");
                res["id"] = req["id"].clone();
                s.write_all(format!("{res}\n\n").as_bytes()).await.unwrap();
            }
        }
    });
    let req = TrampolinePayRequest {
        bolt11: "lnbc1".into(),
        trampoline_node_id: hex::decode(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap(),
        ..Default::default()
    };
    let res = trampolinepay(req, &path).await;
    let _ = std::fs::remove_file(&path);
    let res = res.unwrap();
    assert_eq!(
        (
            res.parts,
            res.amount_msat.msat(),
            res.amount_sent_msat.msat()
        ),
        (2, 3000, 3000)
    );
}

#[tokio::test]
async fn repeat_of_a_pending_two_part_payment_waits_for_all_parts() {
    let hash = "33".repeat(32);
    let path = std::env::temp_dir().join(format!("repeat-pay-pend-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = s.read(&mut chunk).await {
            buf.extend_from_slice(&chunk[..n]);
            if let Ok(req) = serde_json::from_slice::<Value>(&buf) {
                buf.clear();
                let pending_part = |id: u64| {
                    json!({
                        "id": id,
                        "groupid": 2,
                        "partid": id,
                        "payment_hash": hash,
                        "status": "pending",
                        "created_at": 1,
                        "amount_msat": id * 1500,
                        "amount_sent_msat": id * 1510,
                    })
                };
                let complete_part = |id: u64| {
                    json!({
                        "id": id,
                        "groupid": 2,
                        "partid": id,
                        "payment_hash": hash,
                        "status": "complete",
                        "created_at": 1,
                        "amount_msat": id * 1500,
                        "amount_sent_msat": id * 1510,
                        "payment_preimage": hash,
                    })
                };
                let mut res = match req["method"].as_str().unwrap() {
                    "decode" => json!({
                        "result": {
                            "type": "bolt11 invoice",
                            "valid": true,
                            "payment_hash": hash,
                        }
                    }),
                    "listsendpays" => {
                        json!({ "result": { "payments": [pending_part(1), pending_part(2)] } })
                    }
                    _ => match (
                        req["params"]["groupid"].as_u64(),
                        req["params"]["partid"].as_u64().unwrap_or(0),
                    ) {
                        (Some(2), id @ 1..=2) => json!({ "result": complete_part(id) }),
                        (_, id) => json!({
                            "error": {
                                "code": 208,
                                "message": format!("Never attempted payment part {id} for '{hash}'"),
                            }
                        }),
                    },
                };
                res["jsonrpc"] = json!("2.0");
                res["id"] = req["id"].clone();
                s.write_all(format!("{res}\n\n").as_bytes()).await.unwrap();
            }
        }
    });
    let req = TrampolinePayRequest {
        bolt11: "lnbc1".into(),
        trampoline_node_id: hex::decode(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap(),
        ..Default::default()
    };
    let res = trampolinepay(req, &path).await;
    let _ = std::fs::remove_file(&path);
    let res = res.unwrap();
    assert_eq!(
        (
            res.parts,
            res.amount_msat.msat(),
            res.amount_sent_msat.msat()
        ),
        (2, 4500, 4530)
    );
}

#[tokio::test]
async fn repeat_of_a_single_part_payment_without_partid() {
    let hash = "22".repeat(32);
    let path = std::env::temp_dir().join(format!("repeat-pay-one-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = s.read(&mut chunk).await {
            buf.extend_from_slice(&chunk[..n]);
            if let Ok(req) = serde_json::from_slice::<Value>(&buf) {
                buf.clear();
                let single = json!({
                    "id": 1,
                    "groupid": 1,
                    "payment_hash": hash,
                    "status": "complete",
                    "created_at": 1,
                    "amount_msat": 5000,
                    "amount_sent_msat": 5050,
                    "payment_preimage": hash,
                });
                let mut res = match req["method"].as_str().unwrap() {
                    "decode" => json!({
                        "result": {
                            "type": "bolt11 invoice",
                            "valid": true,
                            "payment_hash": hash,
                        }
                    }),
                    "listsendpays" => json!({ "result": { "payments": [single] } }),
                    _ => match req["params"]["partid"].as_u64().unwrap_or(0) {
                        0 => json!({ "result": single }),
                        id => json!({
                            "error": {
                                "code": 208,
                                "message": format!("Never attempted payment part {id} for '{hash}'"),
                            }
                        }),
                    },
                };
                res["jsonrpc"] = json!("2.0");
                res["id"] = req["id"].clone();
                s.write_all(format!("{res}\n\n").as_bytes()).await.unwrap();
            }
        }
    });
    let req = TrampolinePayRequest {
        bolt11: "lnbc1".into(),
        trampoline_node_id: hex::decode(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap(),
        ..Default::default()
    };
    let res = trampolinepay(req, &path).await;
    let _ = std::fs::remove_file(&path);
    let res = res.unwrap();
    assert_eq!(
        (
            res.parts,
            res.amount_msat.msat(),
            res.amount_sent_msat.msat()
        ),
        (1, 5000, 5050)
    );
}
