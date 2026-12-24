use costray::redact::Redactor;
use serde_json::json;

#[test]
fn test_header_redaction_and_allowlist() {
    let r = Redactor::new(true);
    let dummy_ant = ["sk-", "ant-", "api03-12345678901234567890"].concat();
    let dummy_goog = ["AI", "zaSyA", "12345678901234567890123456789012"].concat();
    let headers = vec![
        ("Authorization".into(), "Bearer secret-jwt-value".into()),
        ("X-Api-Key".into(), dummy_ant),
        ("x-goog-api-key".into(), dummy_goog),
        ("Cookie".into(), "sid=abc123".into()),
        ("Proxy-Authorization".into(), "Basic Zm9vOmJhcg==".into()),
        ("X-Custom-Secret".into(), "my-secret".into()),
        ("x-claude-code-session-id".into(), "sess-42".into()),
        ("x-session-id".into(), "sess-99".into()),
        ("x-costray-session-id".into(), "cs-1".into()),
        ("anthropic-beta".into(), "context-1m-2025-08-07".into()),
        ("anthropic-version".into(), "2023-06-01".into()),
        ("openai-beta".into(), "responses=v1".into()),
        ("User-Agent".into(), "claude-cli/2.1".into()),
    ];

    let out = r.redact_headers(&headers);
    let map: std::collections::HashMap<String, String> = out
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();

    for redacted in [
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "cookie",
        "proxy-authorization",
        "x-custom-secret",
    ] {
        assert_eq!(
            map.get(redacted).map(String::as_str),
            Some("<redacted>"),
            "header {redacted}"
        );
    }

    assert_eq!(
        map.get("x-claude-code-session-id").map(String::as_str),
        Some("sess-42")
    );
    assert_eq!(map.get("x-session-id").map(String::as_str), Some("sess-99"));
    assert_eq!(
        map.get("x-costray-session-id").map(String::as_str),
        Some("cs-1")
    );
    assert_eq!(
        map.get("anthropic-beta").map(String::as_str),
        Some("context-1m-2025-08-07")
    );
    assert_eq!(
        map.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );
    assert_eq!(
        map.get("openai-beta").map(String::as_str),
        Some("responses=v1")
    );
    assert_eq!(
        map.get("user-agent").map(String::as_str),
        Some("claude-cli/2.1")
    );
}

#[test]
fn test_compound_key_redaction_and_llm_telemetry_allowlist() {
    let r = Redactor::new(true);
    let payload = json!({
        "access_token": "tok-1",
        "refreshToken": "tok-2",
        "client_secret": "sec-3",
        "x_api_key": "key-4",
        "aws_secret_access_key": "aws-5",
        "dbPassword": "pw-6",
        "max_tokens": 4096,
        "prompt_cache_key": "cache-key-abc",
        "usage": {
            "input_tokens": 1200,
            "output_tokens": 350,
            "cached_tokens": 900,
            "reasoning_tokens": 200,
            "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 900,
            "promptTokenCount": 1200,
            "candidatesTokenCount": 350,
            "cachedContentTokenCount": 900,
            "thoughtsTokenCount": 200,
            "totalTokenCount": 1750
        }
    });

    let out = r.redact_json(&payload);
    for k in [
        "access_token",
        "refreshToken",
        "client_secret",
        "x_api_key",
        "aws_secret_access_key",
        "dbPassword",
    ] {
        assert_eq!(out[k], "<redacted>", "key {k} must be redacted");
    }

    assert_eq!(out["max_tokens"], 4096);
    assert_eq!(out["prompt_cache_key"], "cache-key-abc");
    assert_eq!(out["usage"]["input_tokens"], 1200);
    assert_eq!(out["usage"]["output_tokens"], 350);
    assert_eq!(out["usage"]["cached_tokens"], 900);
    assert_eq!(out["usage"]["reasoning_tokens"], 200);
    assert_eq!(out["usage"]["cache_creation_input_tokens"], 100);
    assert_eq!(out["usage"]["cache_read_input_tokens"], 900);
    assert_eq!(out["usage"]["promptTokenCount"], 1200);
    assert_eq!(out["usage"]["candidatesTokenCount"], 350);
    assert_eq!(out["usage"]["cachedContentTokenCount"], 900);
    assert_eq!(out["usage"]["thoughtsTokenCount"], 200);
    assert_eq!(out["usage"]["totalTokenCount"], 1750);
}

#[test]
fn test_value_regex_scrubbing_in_tool_outputs() {
    let r = Redactor::new(true);
    // Construct synthetic test tokens at runtime so static scanners (e.g. GitHub Secret Scanning)
    // do not flag dummy unit-test fixtures as leaked credentials.
    let k_ant = ["sk-", "ant-", "api03-ABCDEFGH1234567890abcdefgh"].concat();
    let k_oai_proj = ["sk-", "proj-", "XYZ1234567890abcdefghijklmnop"].concat();
    let k_oai = ["sk-", "1234567890abcdefghijklmnop"].concat();
    let k_goog = ["AI", "zaSyD", "1234567890123456789012345678901"].concat();
    let k_ghp = ["gh", "p_", "1234567890abcdefghij1234567890"].concat();
    let k_ghpat = ["github_", "pat_", "1234567890abcdefghij123456"].concat();
    let k_aws = ["AK", "IA", "IOSFODNN7EXAMPLE"].concat();
    let k_slack = ["xo", "xb-", "1234567890-abcdefghijkl"].concat();
    let k_pem_hdr = ["-----BEGIN ", "RSA PRIVATE KEY-----"].concat();
    let k_pem_ftr = ["-----END ", "RSA PRIVATE KEY-----"].concat();

    let tool_output = format!(
        "Reading .env and logs:\n\
         Anthropic: {k_ant}\n\
         OpenAI: {k_oai_proj} and {k_oai}\n\
         Google: {k_goog}\n\
         GitHub: {k_ghp} and {k_ghpat}\n\
         AWS: {k_aws}\n\
         Slack: {k_slack}\n\
         Header: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.sig\n\
         {k_pem_hdr}\nMIIEpAIBAAKCAQEA12345\n{k_pem_ftr}\n\
         DATABASE_PASSWORD=supersecretvalue\n\
         export STRIPE_API_KEY=rk_live_1234567890\n\
         Keep normal code: let x = 42;\n"
    );

    let payload = json!({
        "messages": [
            {
                "role": "user",
                "content": [{ "type": "tool_result", "content": tool_output }]
            }
        ]
    });

    let out = r.redact_json(&payload);
    let cleaned = out["messages"][0]["content"][0]["content"]
        .as_str()
        .unwrap();

    for leak in [
        k_ant.as_str(),
        k_oai_proj.as_str(),
        k_oai.as_str(),
        k_goog.as_str(),
        k_ghp.as_str(),
        k_ghpat.as_str(),
        k_aws.as_str(),
        k_slack.as_str(),
        "eyJhbGciOiJIUzI1NiI",
        "MIIEpAIBAAKCAQEA12345",
        "supersecretvalue",
        "rk_live_1234567890",
    ] {
        assert!(
            !cleaned.contains(leak),
            "secret leaked: {leak}\nin:\n{cleaned}"
        );
    }

    assert!(cleaned.contains("<redacted:anthropic_key>"));
    assert!(cleaned.contains("<redacted:openai_key>"));
    assert!(cleaned.contains("<redacted:google_key>"));
    assert!(cleaned.contains("<redacted:github_token>"));
    assert!(cleaned.contains("<redacted:aws_key>"));
    assert!(cleaned.contains("<redacted:slack_token>"));
    assert!(cleaned.contains("Bearer <redacted:bearer>"));
    assert!(cleaned.contains("<redacted:private_key>"));
    assert!(cleaned.contains("DATABASE_PASSWORD=<redacted:env>"));
    assert!(cleaned.contains("STRIPE_API_KEY=<redacted:env>"));
    assert!(cleaned.contains("Keep normal code: let x = 42;"));
}

#[test]
fn test_redactor_disabled_passthrough() {
    let r = Redactor::new(false);
    let headers = vec![(
        "Authorization".into(),
        "Bearer live-secret-12345678901234567890".into(),
    )];
    assert_eq!(r.redact_headers(&headers), headers);
    let dummy_ant = ["sk-", "ant-", "api03-12345678901234567890"].concat();
    let payload = json!({"access_token": "raw", "text": dummy_ant});
    assert_eq!(r.redact_json(&payload), payload);
}

#[test]
fn test_github_pat_standalone_redacted() {
    let r = Redactor::new(true);
    let solo = [
        "token: ",
        "github_",
        "pat_",
        "11ABCDEF0123456789_xyz9876543210",
    ]
    .concat();
    let cleaned = r.redact_str(&solo);
    assert!(
        !cleaned.contains("11ABCDEF0123456789"),
        "standalone github_pat_ leaked: {cleaned}"
    );
    assert!(
        cleaned.contains("<redacted:github_token>"),
        "expected redacted tag, got: {cleaned}"
    );
}
