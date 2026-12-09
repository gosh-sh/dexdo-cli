use super::*;
use base64::Engine as _;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn artifact(name: &str, extension: &str) -> Vec<u8> {
    let stack = if matches!(name, "RootPN" | "RootOracle" | "PrivateNote") {
        "dex"
    } else {
        "airegistry"
    };
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../contracts/compiled/{stack}/{name}.{extension}"
        )),
    )
    .unwrap()
}

fn code(name: &str) -> String {
    tvm_client::boc::get_code_from_tvc(
        Arc::new(tvm_client::ClientContext::new(Default::default()).unwrap()),
        tvm_client::boc::ParamsOfGetCodeFromTvc {
            tvc: base64::engine::general_purpose::STANDARD.encode(artifact(name, "tvc")),
        },
    )
    .unwrap()
    .code
}

fn account(name: &str, overrides: Value) -> (String, String) {
    let context = Arc::new(tvm_client::ClientContext::new(Default::default()).unwrap());
    let abi: Value = serde_json::from_slice(&artifact(name, "abi.json")).unwrap();
    let mut fields = serde_json::Map::new();
    for field in abi["fields"].as_array().unwrap() {
        let name = field["name"].as_str().unwrap();
        let value = match field["type"].as_str().unwrap() {
            "bool" => json!(true),
            "cell" => json!(code(match name {
                "_privateNoteCode" => "PrivateNote",
                "_tokenContractCode" => "TokenContract",
                "_rootModelCode" => "RootModel",
                _ => "TokenContract",
            })),
            kind if kind.starts_with("map(") => json!({}),
            kind if kind.starts_with("uint") => json!("0"),
            other => panic!("unhandled fixture storage: {other}"),
        };
        fields.insert(name.into(), value);
    }
    fields.extend(overrides.as_object().unwrap().clone());
    let data = tvm_client::abi::encode_boc(
        context.clone(),
        tvm_client::abi::ParamsOfAbiEncodeBoc {
            params: serde_json::from_value(abi["fields"].clone()).unwrap(),
            data: Value::Object(fields),
            boc_cache: None,
        },
    )
    .unwrap()
    .boc;
    let state_init = tvm_client::boc::encode_state_init(
        context.clone(),
        tvm_client::boc::ParamsOfEncodeStateInit {
            code: Some(code(name)),
            data: Some(data),
            ..Default::default()
        },
    )
    .unwrap()
    .state_init;
    let result = tvm_client::abi::encode_account(
        context,
        tvm_client::abi::ParamsOfEncodeAccount {
            state_init,
            ..Default::default()
        },
    )
    .unwrap();
    (format!("0:{}", result.id), result.account)
}

struct Fixture {
    _root: tempfile::TempDir,
    manifest: std::path::PathBuf,
    reads: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn fixture(mut respond: impl FnMut(&str) -> (u16, Value) + Send + 'static) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = reads.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let body = loop {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&chunk[..n]);
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let size: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                if request.len() >= end + 4 + size {
                    break serde_json::from_slice::<Value>(&request[end + 4..end + 4 + size])
                        .unwrap();
                }
            };
            let query = body["query"].as_str().unwrap();
            assert!(!query.contains("mutation"));
            observed.fetch_add(1, Ordering::SeqCst);
            let (status, body) = respond(query);
            let body = body.to_string();
            socket.write_all(format!("HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("manifest.json");
    std::fs::write(&manifest, json!({"network":"test", "endpoint":endpoint, "version":"4.0.36", "superroot":format!("0:{}","0c".repeat(32)), "dapp_config":"", "dapp_id":"0".repeat(64), "model_registry":format!("0:{}","1".repeat(64))}).to_string()).unwrap();
    Fixture {
        _root: root,
        manifest,
        reads,
        task,
    }
}
fn info(boc: &str, hash: Option<&str>) -> Value {
    json!({"data":{"blockchain":{"account":{"info":{"address":"1".repeat(64),"acc_type_name":"Active","boc":boc,"code_hash":hash,"balance":"0x0","balance_other":[]}}}}})
}

#[tokio::test]
async fn issue_2299_default_seller_registry_recovers_without_policy_override() {
    exercise_default_seller_registry().await;
}

pub(crate) async fn exercise_default_seller_registry() {
    use crate::cli::admin::{ensure_model_resolves, ModelResolutionCaller};
    let model = "registry-recovery-2299";
    let (address, empty) = account("ModelRegistry", json!({}));
    let abi = String::from_utf8(artifact("ModelRegistry", "abi.json")).unwrap();
    let key = dexdo_core::airegistry::run::GetterRunner::new()
        .unwrap()
        .run_getter(
            &abi,
            &address,
            &empty,
            "keyOf",
            json!({"canonicalName":model}),
        )
        .await
        .unwrap()["value0"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, populated) = account("ModelRegistry", json!({"_models":{key:model},"_count":"1"}));
    for (status, failures) in [
        (403, dexdo_core::params::TRANSIENT_READ_ATTEMPTS),
        (400, 1),
        (502, dexdo_core::params::TRANSIENT_READ_ATTEMPTS),
    ] {
        let mut attempt = 0;
        let boc = populated.clone();
        let fixture = fixture(move |_| {
            attempt += 1;
            if attempt <= failures {
                (status, json!({"error":"BAD_TOKEN"}))
            } else {
                (200, info(&boc, None))
            }
        })
        .await;
        ensure_model_resolves(
            ModelResolutionCaller::Seller,
            &fixture.manifest,
            None,
            model,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            fixture.reads.load(Ordering::SeqCst),
            failures + 1,
            "failed snapshots must be read again within the same invocation"
        );
        ensure_model_resolves(
            ModelResolutionCaller::Seller,
            &fixture.manifest,
            None,
            "missing-model",
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            fixture.reads.load(Ordering::SeqCst),
            failures + 1,
            "successful registry answers are cached"
        );
    }
    let fixture = fixture(|_| {
        (
            200,
            json!({"data":{"blockchain":{"account":{"info":null}}}}),
        )
    })
    .await;
    let error = ensure_model_resolves(
        ModelResolutionCaller::Seller,
        &fixture.manifest,
        None,
        model,
        false,
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("no ModelRegistry"));
    assert_eq!(fixture.reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn issue_2299_seller_doctor_recovers_get_details_but_refuses_wrong_pins() {
    exercise_seller_doctor().await;
}

pub(crate) async fn exercise_seller_doctor() {
    for (seller, wrong_pins) in [(true, false), (true, true), (false, false)] {
        let (_, superroot) = account("SuperRoot", json!({}));
        let (_, rootpn) = account("RootPN", json!({}));
        let (_, rootoracle) = account("RootOracle", json!({}));
        let rootpn_hash = dexdo_core::chain::compiled_contract_hash("RootPN").unwrap();
        let oracle_hash = dexdo_core::chain::compiled_contract_hash("RootOracle").unwrap();
        let super_hash = dexdo_core::chain::compiled_contract_hash("SuperRoot").unwrap();
        let wrong_hash = "0".repeat(64);
        let details_reads = Arc::new(AtomicUsize::new(0));
        let observed = details_reads.clone();
        let fixture=fixture(move |query| {
            let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            if query.contains("info { time }") { return (200,json!({"data":{"info":{"time":now*1000},"blockchain":{"blocks":{"edges":[{"node":{"seq_no":1,"gen_utime":now}}]}}}})); }
            if query.contains("blocks(last:1)") { return (200,json!({"data":{"blockchain":{"blocks":{"edges":[{"node":{"gen_utime":now}}]}}}})); }
            if query.contains(&"10".repeat(32)) {
                // RootPN generation read succeeds; the subsequent actual getDetails read fails.
                let attempt=observed.fetch_add(1,Ordering::SeqCst)+1;
                if attempt==2 { return (400,json!({"errors":[{"message":"BAD_TOKEN"}]})); }
                return (200,info(&rootpn,Some(if wrong_pins {&wrong_hash} else {&rootpn_hash})));
            }
            if query.contains(&"15".repeat(32)) { return (200,info(&rootoracle,Some(&oracle_hash))); }
            assert!(query.contains(&"0c".repeat(32)),"unrecognized query: {query}");
            (200,info(&superroot,Some(&super_hash)))
        }).await;
        let result = if seller {
            seller_chain_doctor_preflight(&fixture.manifest, None).await
        } else {
            chain_doctor_preflight(&fixture.manifest, None).await
        };
        if !seller {
            assert!(format!("{:#}", result.unwrap_err()).contains("PrivateNote code hash"));
            assert!(
                details_reads.load(Ordering::SeqCst) <= 4,
                "standalone doctor retains its report semantics"
            );
            continue;
        }
        if wrong_pins {
            assert!(format!("{:#}", result.unwrap_err()).contains("RootPN code hash"));
        } else {
            result.unwrap();
        }
        assert!(
            details_reads.load(Ordering::SeqCst) >= 4,
            "getDetails must perform a new external read in this invocation"
        );
    }
}

#[tokio::test]
async fn issue_2299_buyer_and_admin_registry_refusals_do_not_gain_seller_retries() {
    use crate::cli::admin::{ensure_model_resolves, ModelResolutionCaller};
    for caller in [
        ModelResolutionCaller::Provision,
        ModelResolutionCaller::DeployMarket,
    ] {
        let fixture = fixture(|_| (400, json!({"error":"BAD_TOKEN"}))).await;
        assert!(
            ensure_model_resolves(caller, &fixture.manifest, None, "model", false)
                .await
                .is_err()
        );
        assert_eq!(fixture.reads.load(Ordering::SeqCst), 1);
    }
    let fixture = fixture(|_| (400, json!({"error":"BAD_TOKEN"}))).await;
    assert!(resolve_registry_content_identity(
        RegistryRole::Buyer,
        &fixture.manifest,
        None,
        "model",
        RegistrySuggestions::Skip
    )
    .await
    .is_err());
    assert_eq!(fixture.reads.load(Ordering::SeqCst), 1);
}
