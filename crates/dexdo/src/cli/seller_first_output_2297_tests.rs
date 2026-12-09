use super::*;
use clap::{CommandFactory, Parser};
use dexdo_core::params::{
    SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS, UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT,
};

#[test]
fn seller_cli_default_and_override_reach_both_provider_configs() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().join("models.json");
    for base_url in ["https://example.invalid/v1", "https://api.anthropic.com"] {
        std::fs::write(
            &models,
            serde_json::json!({"models":{"m":{
                "frame_model":"vendor--model--v1", "served_model":"m", "base_url":base_url,
                "api_key_env":"PATH", "tokenizer_family":"test", "price_per_tick":1
            }}})
            .to_string(),
        )
        .unwrap();
        for override_seconds in [None, Some("125")] {
            for response_seconds in [None, Some("360")] {
                let mut argv = vec![
                    "dexdo",
                    "seller",
                    "--model",
                    "m",
                    "--models",
                    models.to_str().unwrap(),
                ];
                if let Some(seconds) = override_seconds {
                    argv.extend(["--provider-stream-first-output-timeout", seconds]);
                }
                if let Some(seconds) = response_seconds {
                    argv.extend(["--provider-non-stream-response-timeout", seconds]);
                }
                let crate::Command::Seller(args) =
                    crate::Cli::try_parse_from(argv).unwrap().command
                else {
                    panic!("seller command");
                };
                let expected = std::time::Duration::from_secs(
                    override_seconds.map_or(SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS.get(), |s| {
                        s.parse().unwrap()
                    }),
                );
                let expected_response = response_seconds
                    .map_or(UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT, |s| {
                        std::time::Duration::from_secs(s.parse().unwrap())
                    });
                let timeouts = match seller_upstream(&args, Some("m"), None).unwrap() {
                    dexdo::seller::UpstreamConfig::OpenAi(cfg) => {
                        (cfg.first_output_timeout, cfg.response_timeout)
                    }
                    dexdo::seller::UpstreamConfig::Anthropic(cfg) => {
                        (cfg.first_output_timeout, cfg.response_timeout)
                    }
                    _ => panic!("real provider"),
                };
                assert_eq!(timeouts, (expected, expected_response));
            }
        }
    }
}

#[test]
fn provider_timeout_cli_is_positive_finite_and_seller_only() {
    for flag in [
        "--provider-stream-first-output-timeout",
        "--provider-non-stream-response-timeout",
    ] {
        for invalid in [
            "0",
            "-1",
            "1.5",
            "inf",
            "18446744073709551615",
            "18446744073709551616",
        ] {
            assert!(
                crate::Cli::try_parse_from(["dexdo", "seller", flag, invalid,]).is_err(),
                "accepted {invalid}"
            );
        }
        assert!(crate::Cli::try_parse_from(["dexdo", "buyer", flag, "120",]).is_err());
    }
    let mut command = crate::Cli::command();
    let help = command
        .find_subcommand_mut("seller")
        .unwrap()
        .render_long_help()
        .to_string();
    for text in [
        "--provider-stream-first-output-timeout <SECONDS>",
        "--provider-non-stream-response-timeout <SECONDS>",
        "complete response for stream: false",
        "partial body data do not reset",
        "health checks",
        "buyers cannot extend",
    ] {
        assert!(help.contains(text), "missing {text}: {help}");
    }
    assert!(help.contains(&format!(
        "[default: {}]",
        SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS
    )));
    assert!(help.contains(&format!(
        "[default: {}]",
        UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT.as_secs()
    )));
}
