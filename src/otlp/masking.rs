use once_cell::sync::OnceCell;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::AnyValue;
use opentelemetry_proto::tonic::trace::v1::ResourceSpans;
use regex::Regex;
use std::env;
use tracing::warn;

const DASH0_MASK_RULES_ENV: &str = "DASH0_MASK_RULES";
const DASH0_MASK_ENV_VARS_ENV: &str = "DASH0_MASK_ENV_VARS";
const DASH0_MASK_SPAN_ATTRIBUTES_ENV: &str = "DASH0_MASK_SPAN_ATTRIBUTES";

pub struct MaskingRules {
    pub global: Vec<Regex>,
}

// Must match DASH0_DEFAULT_MASK_RULES in opt/shared.sh, which applies the same defaults to
// the language distros (checked by opt/test/shared.test.sh).
pub(crate) static DEFAULT_MASKING_PATTERNS: &[&str] = &[
    ".*pass.*",
    ".*key.*",
    ".*secret.*",
    ".*credential.*",
    ".*passphrase.*",
    ".*token.*",
    ".*signature.*",
    ".*authorization.*",
    ".*cookie.*",
];

static MASKING_RULES: OnceCell<MaskingRules> = OnceCell::new();
static ENV_VAR_MASKING_RULES: OnceCell<MaskingRules> = OnceCell::new();
static SPAN_ATTRIBUTE_MASKING_RULES: OnceCell<Option<MaskingRules>> = OnceCell::new();

fn patterns_to_rules(patterns: &[&str]) -> MaskingRules {
    let global = patterns
        .iter()
        .filter_map(|pattern| Regex::new(&format!("(?i){}", pattern)).ok())
        .collect();

    MaskingRules { global }
}

fn default_masking_rules() -> MaskingRules {
    patterns_to_rules(DEFAULT_MASKING_PATTERNS)
}

pub fn init_masking_rules() {
    MASKING_RULES.get_or_init(|| match env::var(DASH0_MASK_RULES_ENV) {
        Ok(value) => match serde_json::from_str::<Vec<String>>(&value) {
            Ok(patterns) => {
                let pattern_refs: Vec<&str> = patterns.iter().map(|s| s.as_str()).collect();
                patterns_to_rules(&pattern_refs)
            }
            Err(e) => {
                warn!(
                    "Failed to parse {} as JSON array of strings: {}. Using default masking rules.",
                    DASH0_MASK_RULES_ENV, e
                );
                default_masking_rules()
            }
        },
        Err(_) => default_masking_rules(),
    });

    ENV_VAR_MASKING_RULES.get_or_init(|| match env::var(DASH0_MASK_ENV_VARS_ENV) {
        Ok(value) => match serde_json::from_str::<Vec<String>>(&value) {
            Ok(patterns) => {
                let pattern_refs: Vec<&str> = patterns.iter().map(|s| s.as_str()).collect();
                patterns_to_rules(&pattern_refs)
            }
            Err(e) => {
                warn!(
                    "Failed to parse {} as JSON array of strings: {}. Will use general masking rules.",
                    DASH0_MASK_ENV_VARS_ENV, e
                );
                MaskingRules { global: vec![] }
            }
        },
        Err(_) => MaskingRules { global: vec![] },
    });

    span_attribute_masking_rules();
}

pub fn get_masking_rules() -> &'static MaskingRules {
    MASKING_RULES.get_or_init(default_masking_rules)
}

fn span_attribute_masking_rules() -> Option<&'static MaskingRules> {
    SPAN_ATTRIBUTE_MASKING_RULES
        .get_or_init(|| {
            let setting = env::var(DASH0_MASK_SPAN_ATTRIBUTES_ENV).ok()?;
            match setting.as_str() {
                "false" => None,
                "true" => Some(MaskingRules {
                    global: get_masking_rules().global.clone(),
                }),
                _ => {
                    let parsed = serde_json::from_str::<Vec<String>>(&setting)
                        .ok()
                        .and_then(|patterns| {
                            patterns
                                .iter()
                                .map(|pattern| Regex::new(&format!("(?i){}", pattern)))
                                .collect::<Result<Vec<_>, _>>()
                                .ok()
                        });
                    match parsed {
                        Some(global) => Some(MaskingRules { global }),
                        None => {
                            warn!(
                                "Ignoring {}: expected false, true, or a JSON array of valid regular expressions. Span attribute masking is disabled.",
                                DASH0_MASK_SPAN_ATTRIBUTES_ENV
                            );
                            None
                        }
                    }
                }
            }
        })
        .as_ref()
        .filter(|rules| !rules.global.is_empty())
}

/// Mask only top-level span attributes, after correlation and span enrichment.
/// Payload logs, resource attributes, events and links are outside this pass.
pub fn mask_span_attributes(resource_spans: &mut [ResourceSpans]) {
    let Some(rules) = span_attribute_masking_rules() else {
        return;
    };

    for resource in resource_spans {
        for scope in &mut resource.scope_spans {
            for span in &mut scope.spans {
                for attribute in &mut span.attributes {
                    if should_mask(&attribute.key, rules) {
                        attribute.value = Some(AnyValue {
                            value: Some(Value::StringValue(MASKED_VALUE.to_string())),
                        });
                    }
                }
            }
        }
    }
}

const MASKED_VALUE: &str = "****";

fn should_mask(key: &str, rules: &MaskingRules) -> bool {
    rules.global.iter().any(|r| r.is_match(key))
}

fn mask_value(value: &mut serde_json::Value, rules: &MaskingRules) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if should_mask(key, rules) {
                    *val = serde_json::Value::String(MASKED_VALUE.to_string());
                } else {
                    mask_value(val, rules);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                mask_value(item, rules);
            }
        }
        _ => {}
    }
}

pub fn mask_json_string(json_str: &str) -> String {
    let rules = get_masking_rules();

    match serde_json::from_str::<serde_json::Value>(json_str) {
        Ok(mut value) => {
            mask_value(&mut value, rules);
            serde_json::to_string(&value).unwrap_or_else(|_| json_str.to_string())
        }
        Err(_) => json_str.to_string(),
    }
}

fn get_env_var_masking_rules() -> &'static MaskingRules {
    ENV_VAR_MASKING_RULES.get_or_init(|| MaskingRules { global: vec![] })
}

pub fn mask_env_vars(
    env_map: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let env_rules = get_env_var_masking_rules();
    let rules = if env_rules.global.is_empty() {
        get_masking_rules()
    } else {
        env_rules
    };

    env_map
        .into_iter()
        .map(|(key, value)| {
            if should_mask(&key, rules) {
                (key, serde_json::Value::String(MASKED_VALUE.to_string()))
            } else {
                (key, value)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_masking_rules_has_nine_patterns() {
        let rules = default_masking_rules();
        assert_eq!(rules.global.len(), 9);
    }

    #[test]
    fn test_default_rules_match_sensitive_keys() {
        let rules = default_masking_rules();

        let sensitive_keys = vec![
            "password",
            "api_key",
            "secret_token",
            "aws_credential",
            "passphrase",
            "PASSWORD",
            "API_KEY",
            "Authorization",
            "x-amz-signature",
            "Cookie",
            "set-cookie",
            "cookies",
        ];

        for key in sensitive_keys {
            let matches = rules.global.iter().any(|r| r.is_match(key));
            assert!(matches, "Expected '{}' to match masking rules", key);
        }
    }

    #[test]
    fn test_default_rules_do_not_match_safe_keys() {
        let rules = default_masking_rules();

        let safe_keys = vec!["username", "email", "timestamp", "request_id"];

        for key in safe_keys {
            let matches = rules.global.iter().any(|r| r.is_match(key));
            assert!(!matches, "Expected '{}' to NOT match masking rules", key);
        }
    }

    #[test]
    fn test_patterns_to_rules_creates_case_insensitive_regex() {
        let patterns = &[".*token.*"];
        let rules = patterns_to_rules(patterns);

        assert!(rules.global[0].is_match("token"));
        assert!(rules.global[0].is_match("TOKEN"));
        assert!(rules.global[0].is_match("my_token_here"));
    }

    #[test]
    fn test_patterns_to_rules_skips_invalid_regex() {
        let patterns = &[".*valid.*", "[invalid"];
        let rules = patterns_to_rules(patterns);

        assert_eq!(rules.global.len(), 1);
    }

    #[test]
    fn test_custom_patterns_from_json() {
        let json = r#"[".*custom.*", ".*private.*"]"#;
        let patterns: Vec<String> = serde_json::from_str(json).unwrap();
        let pattern_refs: Vec<&str> = patterns.iter().map(|s| s.as_str()).collect();
        let rules = patterns_to_rules(&pattern_refs);

        assert_eq!(rules.global.len(), 2);
        assert!(rules.global.iter().any(|r| r.is_match("custom_field")));
        assert!(rules.global.iter().any(|r| r.is_match("private_data")));
    }

    #[test]
    fn test_mask_json_string_masks_sensitive_keys() {
        let input = r#"{"username": "john", "password": "secret123"}"#;
        let result = mask_json_string(input);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["username"], "john");
        assert_eq!(parsed["password"], "****");
    }

    #[test]
    fn test_mask_json_string_masks_nested_objects() {
        let input = r#"{"user": {"name": "john", "api_key": "abc123"}}"#;
        let result = mask_json_string(input);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["user"]["name"], "john");
        assert_eq!(parsed["user"]["api_key"], "****");
    }

    #[test]
    fn test_mask_json_string_masks_entire_array_when_key_matches() {
        let input = r#"{"secrets": ["a", "b", "c"], "names": ["john", "jane"]}"#;
        let result = mask_json_string(input);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["secrets"], "****");
        assert!(parsed["names"].is_array());
    }

    #[test]
    fn test_mask_json_string_recurses_into_arrays() {
        let input = r#"{"items": [{"name": "item1", "secret_code": "xyz"}]}"#;
        let result = mask_json_string(input);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["items"][0]["name"], "item1");
        assert_eq!(parsed["items"][0]["secret_code"], "****");
    }

    #[test]
    fn test_mask_json_string_returns_original_on_invalid_json() {
        let input = "not valid json";
        let result = mask_json_string(input);
        assert_eq!(result, input);
    }

    /// Credentials and session cookies in the headers of HTTP-triggered events and
    /// responses are masked by default, in every shape Lambda delivers them. Every
    /// sensitive value below contains "leaked"; `kept` must survive masking unchanged.
    #[test]
    fn test_default_rules_mask_credentials_in_http_trigger_payloads() {
        let cases = [
            // API Gateway REST API (payload v1): header names as the client sent them,
            // in both `headers` and `multiValueHeaders`.
            (
                "REST API event",
                r#"{"resource":"/orders","httpMethod":"GET",
                    "headers":{"Authorization":"Bearer leaked-jwt","Proxy-Authorization":"Basic leaked-basic",
                               "Cookie":"session=leaked-session","Host":"api.example.com"},
                    "multiValueHeaders":{"Authorization":["Bearer leaked-jwt"],"Proxy-Authorization":["Basic leaked-basic"],
                                         "Cookie":["session=leaked-session"],"Host":["api.example.com"]},
                    "requestContext":{"requestId":"r-1"}}"#,
                "api.example.com",
            ),
            // API Gateway HTTP API (payload v2) and Function URLs: lower-case header
            // names, and the Cookie header moved to a top-level `cookies` array.
            (
                "HTTP API event",
                r#"{"version":"2.0","routeKey":"GET /orders",
                    "headers":{"authorization":"Bearer leaked-jwt","proxy-authorization":"Basic leaked-basic",
                               "host":"api.example.com"},
                    "cookies":["session=leaked-session","theme=leaked-theme"],
                    "requestContext":{"requestId":"r-1"}}"#,
                "api.example.com",
            ),
            // ALB with multi-value headers disabled: `headers` only.
            (
                "ALB event",
                r#"{"requestContext":{"elb":{"targetGroupArn":"arn:aws:elasticloadbalancing:eu-west-1:123456789012:targetgroup/tg/1"}},
                    "headers":{"authorization":"Basic leaked-basic","cookie":"session=leaked-session",
                               "host":"api.example.com"}}"#,
                "api.example.com",
            ),
            // ALB with multi-value headers enabled: `multiValueHeaders` only.
            (
                "ALB event, multi-value headers",
                r#"{"requestContext":{"elb":{"targetGroupArn":"arn:aws:elasticloadbalancing:eu-west-1:123456789012:targetgroup/tg/1"}},
                    "multiValueHeaders":{"authorization":["Basic leaked-basic"],"cookie":["session=leaked-session"],
                                         "host":["api.example.com"]}}"#,
                "api.example.com",
            ),
            // REST API return value: Set-Cookie in `headers` and `multiValueHeaders`.
            (
                "REST API return value",
                r#"{"statusCode":200,
                    "headers":{"Set-Cookie":"session=leaked-session","Content-Type":"application/json"},
                    "multiValueHeaders":{"Set-Cookie":["session=leaked-session","theme=leaked-theme"]},
                    "body":"{}"}"#,
                "application/json",
            ),
            // HTTP API return value: a `cookies` array and a set-cookie header.
            (
                "HTTP API return value",
                r#"{"statusCode":200,"cookies":["session=leaked-session"],
                    "headers":{"set-cookie":"theme=leaked-theme","content-type":"application/json"},
                    "body":"{}"}"#,
                "application/json",
            ),
        ];

        for (name, payload, kept) in cases {
            let masked = mask_json_string(payload);
            assert!(
                !masked.contains("leaked"),
                "{}: a sensitive value was not masked: {}",
                name,
                masked
            );
            assert!(
                masked.contains(kept),
                "{}: expected {:?} to stay unmasked: {}",
                name,
                kept,
                masked
            );
        }
    }

    #[test]
    fn test_mask_json_string_handles_deeply_nested() {
        let input = r#"{"level1": {"level2": {"level3": {"password": "deep"}}}}"#;
        let result = mask_json_string(input);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["level1"]["level2"]["level3"]["password"], "****");
    }

    #[test]
    fn test_mask_env_vars_masks_sensitive_keys() {
        let mut env_map = serde_json::Map::new();
        env_map.insert(
            "PATH".to_string(),
            serde_json::Value::String("/usr/bin".to_string()),
        );
        env_map.insert(
            "AWS_SECRET_ACCESS_KEY".to_string(),
            serde_json::Value::String("super-secret".to_string()),
        );
        env_map.insert(
            "API_KEY".to_string(),
            serde_json::Value::String("my-api-key".to_string()),
        );
        env_map.insert(
            "HOME".to_string(),
            serde_json::Value::String("/home/user".to_string()),
        );

        let result = mask_env_vars(env_map);

        assert_eq!(result["PATH"], "/usr/bin");
        assert_eq!(result["AWS_SECRET_ACCESS_KEY"], "****");
        assert_eq!(result["API_KEY"], "****");
        assert_eq!(result["HOME"], "/home/user");
    }

    #[test]
    fn test_mask_env_vars_handles_empty_map() {
        let env_map = serde_json::Map::new();
        let result = mask_env_vars(env_map);
        assert!(result.is_empty());
    }

    #[test]
    fn test_mask_env_vars_masks_password_variations() {
        let mut env_map = serde_json::Map::new();
        env_map.insert(
            "DB_PASSWORD".to_string(),
            serde_json::Value::String("dbpass123".to_string()),
        );
        env_map.insert(
            "MY_PASSPHRASE".to_string(),
            serde_json::Value::String("phrase123".to_string()),
        );
        env_map.insert(
            "CREDENTIAL_FILE".to_string(),
            serde_json::Value::String("/path/to/creds".to_string()),
        );

        let result = mask_env_vars(env_map);

        assert_eq!(result["DB_PASSWORD"], "****");
        assert_eq!(result["MY_PASSPHRASE"], "****");
        assert_eq!(result["CREDENTIAL_FILE"], "****");
    }

    #[test]
    fn test_mask_env_vars_falls_back_to_global_rules_when_env_rules_empty() {
        // Verify that ENV_VAR_MASKING_RULES is empty (no custom rules set)
        let env_rules = get_env_var_masking_rules();
        assert!(
            env_rules.global.is_empty(),
            "ENV_VAR_MASKING_RULES should be empty for this test"
        );

        // Create env map with keys that match global MASKING_RULES patterns
        let mut env_map = serde_json::Map::new();
        env_map.insert(
            "AWS_SECRET_ACCESS_KEY".to_string(),
            serde_json::Value::String("secret-value".to_string()),
        );
        env_map.insert(
            "SAFE_VAR".to_string(),
            serde_json::Value::String("visible".to_string()),
        );

        let result = mask_env_vars(env_map);

        // Should be masked using global rules (fallback)
        assert_eq!(result["AWS_SECRET_ACCESS_KEY"], "****");
        assert_eq!(result["SAFE_VAR"], "visible");
    }
}
