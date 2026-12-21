//! Interactive configuration menu and cancellable terminal input.

use super::auth::{
    mask_api_key, print_provider_switch_guidance, provider_auth_method, verify_api_key,
};
use super::{Config, ConfigError, Lang, RedactorConfig, config_path, load_config, save_config};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, is_raw_mode_enabled};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Select};

/// Keep echo disabled between key reads, including while pasted input is queued.
struct PasswordRawMode {
    restore: bool,
}

impl PasswordRawMode {
    fn new() -> std::io::Result<Self> {
        let restore = !is_raw_mode_enabled()?;
        enable_raw_mode()?;
        Ok(Self { restore })
    }

    fn restore(&mut self) -> std::io::Result<()> {
        if self.restore {
            disable_raw_mode()?;
            self.restore = false;
        }
        Ok(())
    }
}

impl Drop for PasswordRawMode {
    fn drop(&mut self) {
        // Also restore on early returns and unwinding; normal completion reports errors.
        let _ = self.restore();
    }
}

#[cfg(all(test, unix))]
#[path = "terminal_tests.rs"]
mod terminal_tests;

/// Reads a line of terminal input with Esc-to-cancel support.
///
/// Esc returns `None` (cancel), Enter returns the typed input. When `mask` is
/// set, typed characters echo as `*` (password mode). When a `default` is
/// given, Enter on empty input returns it.
fn read_line_with_esc(
    prompt: &str,
    default: Option<&str>,
    mask: bool,
) -> Result<Option<String>, ConfigError> {
    use console::{Key, Term};
    let term = Term::stderr();
    term.write_str(prompt)?;
    let mut input = String::new();
    loop {
        let key = if mask {
            term.read_key_raw()?
        } else {
            term.read_key()?
        };
        match key {
            Key::Escape => {
                if !mask {
                    term.write_line("")?;
                }
                return Ok(None);
            }
            Key::Enter => {
                if !mask {
                    term.write_line("")?;
                }
                let value = match default {
                    Some(default) if input.is_empty() => default.to_string(),
                    _ => input,
                };
                return Ok(Some(value));
            }
            Key::Backspace => {
                if !input.is_empty() {
                    input.pop();
                    term.clear_chars(1)?;
                }
            }
            Key::CtrlC => return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into()),
            Key::Char(c) if mask && !c.is_ascii_control() => {
                input.push(c);
                term.write_str("*")?;
            }
            Key::Char(c) if !c.is_ascii_control() => {
                input.push(c);
                eprint!("{c}");
            }
            _ => {}
        }
    }
}

fn read_input_with_esc(prompt: &str, default: &str) -> Result<Option<String>, ConfigError> {
    read_line_with_esc(prompt, Some(default), false)
}

fn read_password_with_esc(prompt: &str) -> Result<Option<String>, ConfigError> {
    let term = console::Term::stderr();
    if !term.is_term() {
        return Err(std::io::Error::other("Password input requires a terminal").into());
    }
    let mut raw_mode = PasswordRawMode::new()?;
    let result = read_line_with_esc(prompt, None, true);
    raw_mode.restore()?;
    term.write_line("")?;
    result
}

/// Interactive flow for changing a provider API key: prompt, confirm, save, verify.
/// Returns without changes when the user cancels at any step.
async fn prompt_provider_api_key(
    config: &mut Config,
    config_file: &std::path::Path,
    theme: &ColorfulTheme,
    provider: &str,
    provider_label: &str,
) -> Result<(), ConfigError> {
    let green = "\x1b[32m";
    let reset = "\x1b[0m";

    let key_prompt = crate::messages::config::new_provider_api_key(provider_label);
    let Some(new_key) = read_password_with_esc(&key_prompt)? else {
        return Ok(());
    };
    let new_key = new_key.trim().to_string();

    if new_key.is_empty() {
        return Ok(());
    }
    let confirmed = Confirm::with_theme(theme)
        .with_prompt(crate::messages::config::confirm_provider_api_key(
            provider_label,
        ))
        .default(false)
        .interact_opt()?;
    if confirmed != Some(true) {
        return Ok(());
    }
    let old_masked = mask_api_key(config.llm.api_key_for_provider(provider));
    config.llm.set_api_key_for_provider(provider, new_key);
    save_config(config, config_file)?;
    eprintln!(
        "{green}{}{reset}",
        crate::messages::config::changed(
            &old_masked,
            &mask_api_key(config.llm.api_key_for_provider(provider))
        )
    );
    verify_api_key(
        provider,
        config.llm.api_key_for_provider(provider),
        config.llm.anthropic_workspace_id.as_deref(),
    )
    .await;
    eprintln!();
    Ok(())
}

/// Interactive selector for Google AI Studio models.
fn prompt_google_model(
    config: &mut Config,
    config_file: &std::path::Path,
    theme: &ColorfulTheme,
) -> Result<(), ConfigError> {
    let green = "\x1b[32m";
    let dim = "\x1b[2m";
    let reset = "\x1b[0m";

    let models = crate::analyzer::google::AVAILABLE_MODELS;
    let current = config.llm.google_model.as_deref().unwrap_or("").to_string();
    let current_idx = models.iter().position(|&m| m == current).unwrap_or(0);

    let Some(chosen) = Select::with_theme(theme)
        .with_prompt(crate::messages::config::GOOGLE_MODEL)
        .items(models)
        .default(current_idx)
        .interact_opt()?
    else {
        return Ok(());
    };

    let selected = models[chosen];
    if current == selected {
        eprintln!("{dim}{}{reset}\n", crate::messages::config::NO_CHANGE);
    } else {
        let old_label = if current.is_empty() {
            "not set"
        } else {
            current.as_str()
        };
        config.llm.google_model = Some(selected.to_string());
        save_config(config, config_file)?;
        eprintln!(
            "{green}{}{reset}\n",
            crate::messages::config::changed(old_label, selected)
        );
    }
    Ok(())
}

/// `rwd config` (no args) — interactive menu for changing settings.
pub(crate) async fn run_config_interactive() -> Result<(), ConfigError> {
    let config_file = config_path()?;

    if !config_file.exists() {
        return Err(crate::messages::config::NO_CONFIG.into());
    }

    let mut config = load_config(&config_file)?;
    let theme = ColorfulTheme::default();

    let cyan = "\x1b[36m";
    let dim = "\x1b[2m";
    let reset = "\x1b[0m";

    eprintln!("{dim}{}{reset}", crate::messages::config::NAV_HINT);

    loop {
        let redactor_status = if config.is_redactor_enabled() {
            "on"
        } else {
            "off"
        };
        let openai_detail = if config.llm.provider == "openai" {
            "active"
        } else {
            "inactive"
        };
        let anthropic_detail = if config.llm.provider == "anthropic" {
            "active"
        } else {
            "inactive"
        };
        let google_detail = if config.llm.provider == "google" {
            "active"
        } else {
            "inactive"
        };
        let items = vec![
            format!(
                "{cyan}provider{reset}      {dim}[{}]{reset}",
                config.llm.provider
            ),
            format!(
                "{cyan}openai-api-key{reset}    {dim}[{} ({openai_detail})]{reset}",
                mask_api_key(&config.llm.openai_api_key)
            ),
            format!(
                "{cyan}anthropic-api-key{reset} {dim}[{} ({anthropic_detail})]{reset}",
                mask_api_key(&config.llm.anthropic_api_key)
            ),
            format!(
                "{cyan}google-api-key{reset}    {dim}[{} ({google_detail})]{reset}",
                mask_api_key(&config.llm.google_api_key)
            ),
            format!(
                "{cyan}google-model{reset}      {dim}[{}]{reset}",
                config
                    .llm
                    .google_model
                    .as_deref()
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or("not set")
            ),
            format!(
                "{cyan}output-path{reset}   {dim}[{}]{reset}",
                config.output.path
            ),
            format!(
                "{cyan}redactor{reset}      {dim}[{}]{reset}",
                redactor_status
            ),
            format!(
                "{cyan}lang{reset}          {dim}[{}]{reset}",
                config.lang.as_ref().map_or("not set", |l| match l {
                    Lang::En => "en",
                    Lang::Ko => "ko",
                })
            ),
            format!(
                "{cyan}anthropic-workspace-id{reset} {dim}[{}]{reset}",
                config
                    .llm
                    .anthropic_workspace_id
                    .as_deref()
                    .unwrap_or("not set")
            ),
            format!("{dim}{}{reset}", crate::messages::config::EXIT),
        ];

        let selection = Select::with_theme(&theme)
            .with_prompt(crate::messages::config::SELECT_SETTING)
            .items(&items)
            .default(0)
            .interact_opt()?;

        let Some(selection) = selection else { break };

        let green = "\x1b[32m";
        let yellow = "\x1b[33m";

        match selection {
            // provider
            0 => {
                let old = config.llm.provider.clone();
                let providers = ["anthropic", "openai", "google"];
                let current_idx = providers.iter().position(|&p| p == old).unwrap_or(0);

                let Some(chosen) = Select::with_theme(&theme)
                    .with_prompt(crate::messages::config::LLM_PROVIDER)
                    .items(&providers)
                    .default(current_idx)
                    .interact_opt()?
                else {
                    continue;
                };

                let new_provider = providers[chosen];
                if new_provider == old {
                    eprintln!("{dim}{}{reset}\n", crate::messages::config::NO_CHANGE);
                } else {
                    config.llm.provider = new_provider.to_string();
                    save_config(&config, &config_file)?;
                    eprintln!(
                        "{green}{}{reset}",
                        crate::messages::config::changed(&old, new_provider)
                    );
                    eprintln!(
                        "{dim}{}{reset}",
                        crate::messages::config::provider_now_uses(
                            new_provider,
                            provider_auth_method(new_provider),
                        )
                    );
                    if new_provider == "google"
                        && config
                            .llm
                            .google_model
                            .as_deref()
                            .is_none_or(|m| m.trim().is_empty())
                    {
                        prompt_google_model(&mut config, &config_file, &theme)?;
                    }
                    print_provider_switch_guidance(&old, new_provider, &config.llm);
                    verify_api_key(
                        &config.llm.provider,
                        config.llm.api_key_for_provider(&config.llm.provider),
                        config.llm.anthropic_workspace_id.as_deref(),
                    )
                    .await;
                    eprintln!();
                }
            }
            // openai-api-key
            1 => {
                prompt_provider_api_key(&mut config, &config_file, &theme, "openai", "OpenAI")
                    .await?;
            }
            // anthropic-api-key
            2 => {
                prompt_provider_api_key(
                    &mut config,
                    &config_file,
                    &theme,
                    "anthropic",
                    "Anthropic",
                )
                .await?;
            }
            // google-api-key
            3 => {
                prompt_provider_api_key(&mut config, &config_file, &theme, "google", "Google")
                    .await?;
            }
            // google-model
            4 => {
                prompt_google_model(&mut config, &config_file, &theme)?;
            }
            // output-path
            5 => {
                let old = config.output.path.clone();
                let prompt = format!("  {} ({old}): ", crate::messages::config::OUTPUT_PATH);
                let Some(new_path) = read_input_with_esc(&prompt, &old)? else {
                    continue;
                };

                if new_path == old {
                    eprintln!("{dim}{}{reset}\n", crate::messages::config::NO_CHANGE);
                } else {
                    config.output.path = new_path.clone();
                    save_config(&config, &config_file)?;
                    eprintln!(
                        "{green}{}{reset}\n",
                        crate::messages::config::changed(&old, &new_path)
                    );
                }
            }
            // redactor
            6 => {
                let old_enabled = config.is_redactor_enabled();
                let options = ["on", "off"];
                let current_idx = if old_enabled { 0 } else { 1 };

                let Some(chosen) = Select::with_theme(&theme)
                    .with_prompt(crate::messages::config::REDACTOR)
                    .items(&options)
                    .default(current_idx)
                    .interact_opt()?
                else {
                    continue;
                };

                let enabled = chosen == 0;
                if enabled == old_enabled {
                    eprintln!("{dim}{}{reset}\n", crate::messages::config::NO_CHANGE);
                } else {
                    config.redactor = Some(RedactorConfig { enabled });
                    save_config(&config, &config_file)?;
                    let old_label = if old_enabled { "on" } else { "off" };
                    let new_label = options[chosen];
                    eprintln!(
                        "{green}{}{reset}\n",
                        crate::messages::config::changed(old_label, new_label)
                    );
                }
            }
            // lang
            7 => {
                let langs = ["en", "ko"];
                let current_idx = config.lang.as_ref().map_or(0, |l| match l {
                    Lang::En => 0,
                    Lang::Ko => 1,
                });

                let Some(chosen) = Select::with_theme(&theme)
                    .with_prompt(crate::messages::config::LANGUAGE)
                    .items(&langs)
                    .default(current_idx)
                    .interact_opt()?
                else {
                    continue;
                };

                let new_lang = if chosen == 0 { Lang::En } else { Lang::Ko };
                let old_label = config
                    .lang
                    .as_ref()
                    .map_or("not set".to_string(), |l| l.to_string());
                if config.lang.as_ref() == Some(&new_lang) {
                    eprintln!("{dim}{}{reset}\n", crate::messages::config::NO_CHANGE);
                } else {
                    config.lang = Some(new_lang.clone());
                    save_config(&config, &config_file)?;
                    eprintln!(
                        "{green}{}{reset}\n",
                        crate::messages::config::changed(&old_label, &new_lang.to_string())
                    );
                }
            }
            // anthropic-workspace-id
            8 => {
                let old = config.llm.anthropic_workspace_id.as_deref().unwrap_or("");
                let Some(value) =
                    read_input_with_esc("  Anthropic workspace ID (empty clears): ", "")?
                else {
                    continue;
                };
                let parsed = match super::parse_anthropic_workspace_id(&value) {
                    Ok(value) => value,
                    Err(error) => {
                        eprintln!("{yellow}{error}{reset}");
                        continue;
                    }
                };
                if parsed.as_deref().unwrap_or("") != old {
                    config.llm.anthropic_workspace_id = parsed;
                    save_config(&config, &config_file)?;
                    verify_api_key(
                        "anthropic",
                        &config.llm.anthropic_api_key,
                        config.llm.anthropic_workspace_id.as_deref(),
                    )
                    .await;
                }
            }
            // exit
            9 => {
                console::Term::stderr().clear_last_lines(1)?;
                break;
            }
            _ => unreachable!(),
        }
    }

    eprintln!(
        "\x1b[32m{}\x1b[0m",
        crate::messages::config::config_saved(&config_file.display())
    );
    Ok(())
}
