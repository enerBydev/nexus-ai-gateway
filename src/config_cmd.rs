use crate::cli::ConfigAction;
use crate::config::Config;
use anyhow::{Context, Result};
use console::style;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Handle `nexus-ai-gateway config <action>` subcommands
pub fn handle_config(action: ConfigAction, config_path: Option<PathBuf>) -> Result<()> {
    match action {
        ConfigAction::Show => config_show(config_path),
        ConfigAction::Set { key, value, from_file } => {
            let value = resolve_config_value(value, from_file.as_deref())?;
            config_set(&key, &value, config_path.as_deref())
        }
        ConfigAction::Test => config_test(config_path),
    }
}

// ─── config show ──────────────────────────────────────────────────────

fn config_show(config_path: Option<PathBuf>) -> Result<()> {
    let config = Config::from_env_with_path(config_path).context("Failed to load config")?;

    eprintln!();
    eprintln!("{}", style("╔══════════════════════════════════════════════════╗").cyan().bold());
    eprintln!("{}", style("║     NEXUS AI Gateway — Current Configuration     ║").cyan().bold());
    eprintln!("{}", style("╚══════════════════════════════════════════════════╝").cyan().bold());

    // Server section
    eprintln!("\n  {}", style("━━━ Server ━━━").yellow().bold());
    eprintln!("    Port:            {}", style(config.port).green());
    eprintln!(
        "    Debug:           {}",
        if config.debug { style("true").yellow() } else { style("false").dim() }
    );
    eprintln!(
        "    Verbose:         {}",
        if config.verbose { style("true").yellow() } else { style("false").dim() }
    );

    // Concurrency section
    eprintln!("\n  {}", style("━━━ Concurrency ━━━").yellow().bold());
    eprintln!("    Max per model:   {}", style(config.max_concurrent_per_model).green());
    eprintln!("    Permit timeout:  {}s", style(config.permit_timeout_secs).green());
    eprintln!("    Max queue depth: {}", style(config.max_queue_depth).green());

    // Upstream section
    eprintln!("\n  {}", style("━━━ Upstream ━━━").yellow().bold());
    eprintln!(" Type: {}", style(&config.upstream_type).green());
    eprintln!("    Base URL:        {}", style(&config.base_url).green());
    eprintln!("    API Key:         {}", mask_key(&config.api_key));

    // Additional upstreams
    for (name, upstream) in &config.upstreams {
        if name != "default" {
            let type_str = upstream
                .upstream_type
                .map(|t| t.to_string())
                .unwrap_or_else(|| format!("{} (global)", config.upstream_type));
            eprintln!("    {} URL:   {}", style(name).bold(), style(&upstream.base_url).green());
            eprintln!("    {} Key:   {}", style(name).bold(), mask_key(&upstream.api_key));
            eprintln!(" {} Type: {}", style(name).bold(), style(&type_str).cyan());
        }
    }

    // Model mappings
    eprintln!("\n  {}", style("━━━ Model Mappings ━━━").yellow().bold());
    if config.model_map.is_empty() {
        eprintln!("    {}", style("(none configured)").dim());
    } else {
        // Sort by key for consistent output
        let mut entries: Vec<_> = config.model_map.iter().collect();
        entries.sort_by_key(|(k, _)| (*k).clone());

        for (claude_id, route) in entries {
            let route_type = config.get_upstream_type(&route.upstream_name);
            eprintln!(
                " {} -> {}:{} [type={}]",
                style(claude_id).dim(),
                style(&route.upstream_name).cyan(),
                style(&route.target_model).green(),
                style(route_type).yellow()
            );
        }
    }

    // WebFetch section
    eprintln!("\n  {}", style("━━━ WebFetch ━━━").yellow().bold());
    eprintln!(
        "    Enabled:         {}",
        if config.web_fetch_enabled { style("true").green() } else { style("false").dim() }
    );
    eprintln!("    Max retries:     {}", style(config.web_fetch_max_retries).dim());
    eprintln!("    Timeout:         {}s", style(config.web_fetch_timeout_secs).dim());

    eprintln!();
    Ok(())
}

fn mask_key(key: &Option<String>) -> console::StyledObject<String> {
    match key {
        Some(k) if !k.is_empty() => {
            let chars_count = k.chars().count();
            let visible = crate::str_utils::safe_truncate_from_end(k, 4);
            let masked = "*".repeat(chars_count.saturating_sub(4));
            style(format!("{}{}", masked, visible)).cyan()
        }
        _ => style("(not set)".to_string()).dim(),
    }
}

// ─── config set ───────────────────────────────────────────────────────

/// Resolve a configuration value without requiring it in argv.
/// Priority is explicit value, then `--from-file`, then stdin.
fn resolve_config_value(
    value: Option<String>,
    from_file: Option<&std::path::Path>,
) -> Result<String> {
    let raw = match (value, from_file) {
        (Some(value), None) => value,
        (None, Some(path)) => fs::read_to_string(path)
            .with_context(|| format!("Failed to read value from {}", path.display()))?,
        (None, None) => {
            let mut buffer = String::new();
            std::io::stdin()
                .read_to_string(&mut buffer)
                .context("Failed to read value from stdin")?;
            buffer
        }
        (Some(_), Some(_)) => anyhow::bail!("value and --from-file are mutually exclusive"),
    };
    Ok(raw.trim_end_matches(['\r', '\n']).to_string())
}

/// Keys whose values must never be echoed to the terminal or captured logs.
fn is_secret_key(key: &str) -> bool {
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "AUTH"]
        .iter()
        .any(|marker| key.contains(marker))
}

/// Write the env file atomically with owner-only permissions.
/// The temporary file is created with 0600 before any secret is written, and a
/// failed write never truncates the existing configuration.
fn write_private_env_file(path: &std::path::Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("nexus.env");
    let tmp =
        parent.join(format!(".{file_name}.tmp.{}.{}", std::process::id(), rand::random::<u64>()));

    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file =
            options.open(&tmp).with_context(|| format!("Failed to create {}", tmp.display()))?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn config_set(key: &str, value: &str, config_path: Option<&std::path::Path>) -> Result<()> {
    let env_path = match config_path {
        Some(p) => p.to_path_buf(),
        None => find_env_path()?,
    };

    let content = if env_path.exists() { fs::read_to_string(&env_path)? } else { String::new() };

    // Normalize key to uppercase
    let key_upper = key.to_uppercase();

    let mut lines: Vec<String> = content.lines().map(String::from).collect();
    let mut found = false;

    for line in &mut lines {
        // Match KEY= or KEY = (with optional spaces)
        let trimmed = line.trim();
        if trimmed.starts_with(&format!("{}=", key_upper))
            || trimmed.starts_with(&format!("{} =", key_upper))
        {
            *line = format!("{}={}", key_upper, value);
            found = true;
            break;
        }
    }

    if !found {
        // Append to end
        if !lines.is_empty() && !lines.last().is_none_or(|l| l.is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("{}={}", key_upper, value));
    }

    let new_content = lines.join("\n");
    write_private_env_file(&env_path, &new_content)?;

    let shown =
        if is_secret_key(&key_upper) { "<redacted>".to_string() } else { value.to_string() };
    eprintln!(
        "{} {} = {} (in {}, mode 0600)",
        style("✅").green(),
        style(&key_upper).bold(),
        style(shown).green(),
        env_path.display()
    );

    eprintln!("{}", style("   Restart proxy or send SIGHUP for changes to take effect").dim());

    Ok(())
}

// ─── config test ──────────────────────────────────────────────────────

fn config_test(config_path: Option<PathBuf>) -> Result<()> {
    eprintln!();
    eprintln!("{}", style("━━━ Configuration Test ━━━").yellow().bold());

    let config = Config::from_env_with_path(config_path);

    // Test 1: Config loads
    let config = match config {
        Ok(c) => {
            eprintln!("  {} Configuration loaded successfully", style("✅").green());
            c
        }
        Err(e) => {
            eprintln!("  {} Configuration error: {}", style("❌").red(), e);
            return Ok(());
        }
    };

    // Test 2: Upstream connectivity
    eprintln!("  Testing upstream connectivity...");
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(15)).build()?;

    for (name, upstream) in &config.upstreams {
        let url = format!("{}/v1/models", upstream.base_url.trim_end_matches('/'));
        let start = Instant::now();

        let mut req = client.get(&url);
        if let Some(ref key) = upstream.api_key {
            req = req.header("Authorization", format!("Bearer {}", key));
        }

        match req.send() {
            Ok(resp) if resp.status().is_success() => {
                let ms = start.elapsed().as_millis();
                let body: serde_json::Value = resp.json().unwrap_or_default();
                let model_count =
                    body.get("data").and_then(|d| d.as_array()).map(|a| a.len()).unwrap_or(0);
                eprintln!(
                    "  {} Upstream '{}': {}ms, {} models",
                    style("✅").green(),
                    name,
                    ms,
                    model_count
                );
            }
            Ok(resp) => {
                eprintln!("  {} Upstream '{}': HTTP {}", style("❌").red(), name, resp.status());
            }
            Err(e) => {
                eprintln!("  {} Upstream '{}': {}", style("❌").red(), name, e);
            }
        }
    }

    // Test 3: CC binary scan
    eprintln!("  Scanning Claude Code binary...");
    match crate::scan::scan_cc_binary() {
        Ok(result) => {
            eprintln!(
                "  {} CC binary: {} models, {} tools",
                style("✅").green(),
                result.models.len(),
                result.tools.len()
            );
        }
        Err(e) => {
            eprintln!("  {} CC binary: {}", style("[WARN]").yellow(), e);
        }
    }

    // Test 4: Local health check
    eprintln!("  Checking local proxy health...");
    let health_url = format!("http://localhost:{}/health", config.port);
    match client.get(&health_url).timeout(Duration::from_secs(3)).send() {
        Ok(resp) if resp.status().is_success() => {
            eprintln!("  {} Proxy healthy at port {}", style("✅").green(), config.port);
        }
        Ok(resp) => {
            eprintln!("  {} Proxy responded: {}", style("[WARN]").yellow(), resp.status());
        }
        Err(_) => {
            eprintln!("  {} Proxy not running on port {}", style("ℹ️").blue(), config.port);
        }
    }

    // Test 5: Model mapping coverage
    if !config.model_map.is_empty() {
        eprintln!("  {} {} model mappings configured", style("✅").green(), config.model_map.len());
    } else {
        eprintln!("  {} No model mappings — run: nexus-ai-gateway setup", style("[WARN]").yellow());
    }

    eprintln!();
    Ok(())
}

fn find_env_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home).join(".nexus-ai-gateway.env"))
}

#[cfg(test)]
mod config_set_tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nig-config-set-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn writes_atomically_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("perms");
        let path = dir.join(".env");
        fs::write(&path, "PORT=1\nUPSTREAM_API_KEY=old\n").expect("seed");

        config_set("UPSTREAM_API_KEY", "new-value", Some(&path)).expect("config set");

        let content = fs::read_to_string(&path).expect("read");
        assert!(content.contains("UPSTREAM_API_KEY=new-value"));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(
            !fs::read_dir(&dir).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp.")),
            "temporary file must be renamed or removed"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolves_value_from_file_without_argv() {
        let dir = temp_dir("file");
        let path = dir.join("value.txt");
        fs::write(&path, "secret-from-file\n").expect("seed");

        let value = resolve_config_value(None, Some(&path)).expect("resolve");
        assert_eq!(value, "secret-from-file");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secret_keys_are_never_displayed() {
        for key in ["UPSTREAM_API_KEY", "BEACON_AUTH_TOKEN", "TELEMETRY_SECRET_PATH"] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in ["PORT", "UPSTREAM_BASE_URL", "MODEL_MAP_CLAUDE_OPUS_4_6"] {
            assert!(!is_secret_key(key), "{key}");
        }
    }
}

#[cfg(test)]
mod mask_key_tests {
    use super::*;

    #[test]
    fn test_mask_key_shows_last_four() {
        let key = Some("sk-abcdef1234567890".to_string());
        // Should not panic - that's the main test
        let _result = mask_key(&key);
    }

    #[test]
    fn test_mask_key_short_key() {
        let key = Some("abc".to_string());
        // Short key: should still work without panic
        let _result = mask_key(&key);
    }

    #[test]
    fn test_mask_key_empty() {
        let key: Option<String> = None;
        // Should show "(not set)" - should not panic
        let _result = mask_key(&key);
    }

    #[test]
    fn test_mask_key_exactly_four_chars() {
        let key = Some("1234".to_string());
        // Exactly 4 chars - last 4 should be visible
        let _result = mask_key(&key);
    }

    #[test]
    fn test_mask_key_five_chars() {
        let key = Some("12345".to_string());
        // 5 chars, 1 hidden, 4 visible
        let _result = mask_key(&key);
    }

    #[test]
    fn test_mask_key_empty_string() {
        let key = Some("".to_string());
        // Empty string should be treated as not set
        let _result = mask_key(&key);
    }
}
