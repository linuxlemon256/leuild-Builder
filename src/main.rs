#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use leuild_builder::config::{
    DEFAULT_AGENT_NAME, DEFAULT_MAX_STEPS, DEFAULT_MAX_TOKENS, DEFAULT_MODEL,
    DEFAULT_TIMEOUT_SECS, MAX_ALLOWED_STEPS, MAX_ALLOWED_TOKENS, MAX_TIMEOUT_SECS,
    validate_http_url,
};
use leuild_builder::gui::{self, StartupOverrides, UiLanguage};
use leuild_builder::{AgentConfig, ApiProtocol, PermissionMode};

fn main() -> ExitCode {
    let (config, language, startup_notice, overrides) =
        load_gui_startup_with(env::args().skip(1), |key| match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(format!("{key} contains invalid UTF-8")),
        });
    match gui::launch_with_overrides(config, startup_notice, language, overrides) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("failed to launch desktop window: {err}");
            ExitCode::FAILURE
        }
    }
}

fn load_gui_startup_with<I, F>(
    args: I,
    lookup: F,
) -> (AgentConfig, UiLanguage, Option<String>, StartupOverrides)
where
    I: IntoIterator<Item = String>,
    F: Fn(&str) -> std::result::Result<Option<String>, String>,
{
    let mut config = AgentConfig {
        verbose: true,
        ..AgentConfig::default()
    };
    let mut language = UiLanguage::default();
    let mut overrides = StartupOverrides::default();
    let mut warnings = Vec::new();
    let mut explicit_model = false;

    match lookup("LEUILD_AGENT_NAME") {
        Ok(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                warnings.push("LEUILD_AGENT_NAME was empty; using default.".to_string());
            } else {
                config.agent_name = trimmed.to_string();
                overrides.agent_name = true;
            }
        }
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_WORKSPACE") {
        Ok(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                warnings.push("LEUILD_WORKSPACE was empty; using current directory.".to_string());
            } else {
                config.workspace_root = PathBuf::from(trimmed);
                overrides.workspace_root = true;
            }
        }
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_MAX_STEPS") {
        Ok(Some(raw)) => match raw.trim().parse::<usize>() {
            Ok(n) if (1..=MAX_ALLOWED_STEPS).contains(&n) => {
                config.max_steps = n;
                overrides.max_steps = true;
            }
            _ => warnings.push(format!(
                "LEUILD_MAX_STEPS='{raw}' is invalid (expected 1..={MAX_ALLOWED_STEPS}); using {DEFAULT_MAX_STEPS}."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_PROVIDER") {
        Ok(Some(raw)) => match ApiProtocol::parse(&raw) {
            Some(proto) => {
                config.protocol = proto;
                config.model = proto.default_model().to_string();
                overrides.protocol = true;
            }
            None => warnings.push(format!(
                "LEUILD_PROVIDER='{raw}' is invalid (expected local-rule/openai/gemini/anthropic); ignored."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_API_BASE_URL") {
        Ok(Some(raw)) => {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match validate_http_url(trimmed) {
                    Ok(()) => {
                        config.api_base_url = Some(trimmed.to_string());
                        overrides.api_base_url = true;
                    }
                    Err(_) => warnings.push(format!(
                        "LEUILD_API_BASE_URL='{trimmed}' is not a valid http(s) URL; ignored."
                    )),
                }
            }
        }
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_API_KEY") {
        Ok(Some(raw)) => {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                config.api_key = Some(trimmed.to_string());
                overrides.api_key = true;
            }
        }
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_MODEL") {
        Ok(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                warnings.push("LEUILD_MODEL was empty; using default.".to_string());
            } else {
                config.model = trimmed.to_string();
                explicit_model = true;
                overrides.model = true;
            }
        }
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_PERMISSION_MODE") {
        Ok(Some(raw)) => match PermissionMode::parse(&raw) {
            Some(mode) => {
                config.permission_mode = mode;
                overrides.permission_mode = true;
            }
            None => warnings.push(format!(
                "LEUILD_PERMISSION_MODE='{raw}' is invalid (expected read-only/ask/workspace-write); ignored."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_TIMEOUT_SECS") {
        Ok(Some(raw)) => match raw.trim().parse::<u64>() {
            Ok(n) if (1..=MAX_TIMEOUT_SECS).contains(&n) => {
                config.timeout_secs = n;
                overrides.timeout_secs = true;
            }
            _ => warnings.push(format!(
                "LEUILD_TIMEOUT_SECS='{raw}' is invalid (expected 1..={MAX_TIMEOUT_SECS}); using {DEFAULT_TIMEOUT_SECS}."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_MAX_TOKENS") {
        Ok(Some(raw)) => match raw.trim().parse::<u32>() {
            Ok(n) if (1..=MAX_ALLOWED_TOKENS).contains(&n) => {
                config.max_tokens = n;
                overrides.max_tokens = true;
            }
            _ => warnings.push(format!(
                "LEUILD_MAX_TOKENS='{raw}' is invalid (expected 1..={MAX_ALLOWED_TOKENS}); using {DEFAULT_MAX_TOKENS}."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_VERBOSE") {
        Ok(Some(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => {
                config.verbose = true;
                overrides.verbose = true;
            }
            "0" | "false" | "no" | "off" => {
                config.verbose = false;
                overrides.verbose = true;
            }
            other => warnings.push(format!(
                "LEUILD_VERBOSE='{other}' is invalid; keeping step trace enabled."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    match lookup("LEUILD_LANG") {
        Ok(Some(raw)) => match UiLanguage::parse(&raw) {
            Some(parsed) => {
                language = parsed;
                overrides.language = true;
            }
            None => warnings.push(format!(
                "LEUILD_LANG='{raw}' is invalid (expected en/zh); ignored."
            )),
        },
        Ok(None) => {}
        Err(msg) => warnings.push(msg),
    }

    let items: Vec<String> = args.into_iter().collect();
    let mut idx = 0;
    while idx < items.len() {
        match items[idx].as_str() {
            "--workspace" => match items.get(idx + 1) {
                Some(value) if !value.trim().is_empty() => {
                    config.workspace_root = PathBuf::from(value.trim());
                    overrides.workspace_root = true;
                    idx += 2;
                    continue;
                }
                Some(_) => {
                    warnings.push("--workspace value was empty; ignored.".to_string());
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--workspace requires a directory path.".to_string());
                }
            },
            "--max-steps" => match items.get(idx + 1) {
                Some(raw) => {
                    match raw.trim().parse::<usize>() {
                        Ok(n) if (1..=MAX_ALLOWED_STEPS).contains(&n) => {
                            config.max_steps = n;
                            overrides.max_steps = true;
                        }
                        _ => warnings.push(format!(
                            "--max-steps '{raw}' is invalid (expected 1..={MAX_ALLOWED_STEPS}); ignored."
                        )),
                    }
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--max-steps requires a positive integer.".to_string());
                }
            },
            "--provider" => match items.get(idx + 1) {
                Some(raw) => {
                    match ApiProtocol::parse(raw) {
                        Some(proto) => {
                            config.protocol = proto;
                            overrides.protocol = true;
                            if !explicit_model {
                                config.model = proto.default_model().to_string();
                            }
                        }
                        None => warnings.push(format!(
                            "--provider '{raw}' is invalid (expected local-rule/openai/gemini/anthropic); ignored."
                        )),
                    }
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--provider requires a protocol name.".to_string());
                }
            },
            "--mode" => match items.get(idx + 1) {
                Some(raw) => {
                    match PermissionMode::parse(raw) {
                        Some(mode) => {
                            config.permission_mode = mode;
                            overrides.permission_mode = true;
                        }
                        None => warnings.push(format!(
                            "--mode '{raw}' is invalid (expected read-only/ask/workspace-write); ignored."
                        )),
                    }
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--mode requires read-only, ask, or workspace-write.".to_string());
                }
            },
            "--base-url" => match items.get(idx + 1) {
                Some(raw) => {
                    let trimmed = raw.trim();
                    match validate_http_url(trimmed) {
                        Ok(()) => {
                            config.api_base_url = Some(trimmed.to_string());
                            overrides.api_base_url = true;
                        }
                        Err(_) => warnings.push(format!(
                            "--base-url '{trimmed}' is not a valid http(s) URL; ignored."
                        )),
                    }
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--base-url requires an http(s) URL.".to_string());
                }
            },
            "--model" => match items.get(idx + 1) {
                Some(raw) if !raw.trim().is_empty() => {
                    config.model = raw.trim().to_string();
                    explicit_model = true;
                    overrides.model = true;
                    idx += 2;
                    continue;
                }
                Some(_) => {
                    warnings.push("--model value was empty; ignored.".to_string());
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--model requires a model identifier.".to_string());
                }
            },
            "--lang" => match items.get(idx + 1) {
                Some(raw) => {
                    match UiLanguage::parse(raw) {
                        Some(parsed) => {
                            language = parsed;
                            overrides.language = true;
                        }
                        None => warnings.push(format!(
                            "--lang '{raw}' is invalid (expected en/zh); ignored."
                        )),
                    }
                    idx += 2;
                    continue;
                }
                None => {
                    warnings.push("--lang requires a language code (en or zh).".to_string());
                }
            },
            "-v" | "--verbose" => {
                config.verbose = true;
                overrides.verbose = true;
            }
            legacy @ ("run" | "serve" | "doctor" | "tools" | "version" | "help" | "-h" | "--help") => {
                warnings.push(format!(
                    "'{legacy}' is a terminal subcommand; use `leuild-builder-cli {legacy}` for CLI output."
                ));
            }
            unknown => {
                warnings.push(format!("Ignored unrecognized GUI argument '{unknown}'."));
            }
        }
        idx += 1;
    }

    if !config.has_api_key()
        && let Some(std_env) = config.protocol.standard_key_env()
        && let Ok(Some(raw)) = lookup(std_env)
        && !raw.trim().is_empty()
    {
        config.api_key = Some(raw.trim().to_string());
        overrides.api_key = true;
    }

    if config.agent_name.trim().is_empty() {
        config.agent_name = DEFAULT_AGENT_NAME.to_string();
    }
    if config.model.trim().is_empty() {
        config.model = DEFAULT_MODEL.to_string();
    }
    if config.workspace_root.as_os_str().is_empty()
        || config.workspace_root.to_string_lossy().trim().is_empty()
    {
        config.workspace_root = AgentConfig::default().workspace_root;
    }
    if !(1..=MAX_ALLOWED_STEPS).contains(&config.max_steps) {
        config.max_steps = DEFAULT_MAX_STEPS;
    }

    let notice = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join(" "))
    };
    (config, language, notice, overrides)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn preserves_valid_workspace_when_other_env_or_flag_is_invalid() {
        let mut vars = BTreeMap::new();
        vars.insert("LEUILD_MAX_STEPS", "0");
        vars.insert("LEUILD_MODEL", "custom-local");

        let (cfg, lang, notice, overrides) = load_gui_startup_with(
            vec!["--workspace".to_string(), "my-repo".to_string()],
            |k| Ok(vars.get(k).map(|v| (*v).to_string())),
        );

        assert_eq!(cfg.workspace_root, PathBuf::from("my-repo"));
        assert_eq!(cfg.model, "custom-local");
        assert_eq!(cfg.max_steps, DEFAULT_MAX_STEPS);
        assert!(cfg.verbose);
        assert!(overrides.workspace_root);
        assert!(overrides.model);
        assert!(!overrides.language);
        assert_eq!(lang, UiLanguage::En);
        assert!(notice
            .as_deref()
            .is_some_and(|n| n.contains("LEUILD_MAX_STEPS")));
    }

    #[test]
    fn reports_unknown_flags_and_legacy_cli_subcommands() {
        let (_cfg, _lang, notice, _) = load_gui_startup_with(
            vec!["doctor".to_string(), "--bogus".to_string()],
            |_| Ok(None),
        );
        let msg = notice.expect("should report startup notice");
        assert!(msg.contains("leuild-builder-cli doctor"));
        assert!(msg.contains("--bogus"));
    }

    #[test]
    fn respects_explicit_false_verbose_env_and_cli_override() {
        let (cfg_false, _lang, notice_false, _) = load_gui_startup_with(Vec::new(), |k| {
            Ok(if k == "LEUILD_VERBOSE" {
                Some("false".to_string())
            } else {
                None
            })
        });
        assert!(!cfg_false.verbose);
        assert!(notice_false.is_none());

        let (cfg_override, _lang, _, _) = load_gui_startup_with(
            vec![
                "--verbose".to_string(),
                "--max-steps".to_string(),
                "12".to_string(),
                "--mode".to_string(),
                "workspace-write".to_string(),
            ],
            |k| {
                Ok(if k == "LEUILD_VERBOSE" {
                    Some("false".to_string())
                } else {
                    None
                })
            },
        );
        assert!(cfg_override.verbose);
        assert_eq!(cfg_override.max_steps, 12);
        assert_eq!(cfg_override.permission_mode, PermissionMode::WorkspaceWrite);
    }

    #[test]
    fn supports_env_and_cli_ui_language_and_provider_overrides() {
        let (_cfg, env_zh, notice, _) = load_gui_startup_with(Vec::new(), |k| {
            Ok(if k == "LEUILD_LANG" {
                Some("zh-CN".to_string())
            } else {
                None
            })
        });
        assert_eq!(env_zh, UiLanguage::Zh);
        assert!(notice.is_none());

        let (cfg, cli_en, cli_notice, overrides) = load_gui_startup_with(
            vec![
                "--lang".to_string(),
                "en".to_string(),
                "--provider".to_string(),
                "gemini".to_string(),
            ],
            |k| {
                Ok(match k {
                    "LEUILD_LANG" => Some("zh".to_string()),
                    "GEMINI_API_KEY" => Some("gem-secret".to_string()),
                    _ => None,
                })
            },
        );
        assert_eq!(cli_en, UiLanguage::En);
        assert_eq!(cfg.protocol, ApiProtocol::Gemini);
        assert_eq!(cfg.model, "gemini-2.5-flash");
        assert_eq!(cfg.api_key.as_deref(), Some("gem-secret"));
        assert!(overrides.language && overrides.protocol && overrides.api_key);
        assert!(cli_notice.is_none());
    }
}
