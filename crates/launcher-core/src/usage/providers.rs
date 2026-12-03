//! Read-only account probes. Run CLI probes outside projects so their local
//! extensions/configuration do not participate in a background account check.
use super::*;
use crate::model::ProviderKind;
use anyhow::{bail, ensure};

pub fn fetch_provider_quota(
    provider: ProviderKind,
    binary_override: Option<&str>,
    version: Option<&str>,
) -> anyhow::Result<Option<PlanUsage>> {
    match provider {
        ProviderKind::Claude => fetch_claude_plan_usage(version).map(Some),
        ProviderKind::Codex => fetch_codex_plan_usage().map(Some),
        ProviderKind::OpenCode => fetch_opencode_go_plan_usage(),
        ProviderKind::Grok
        | ProviderKind::Amp
        | ProviderKind::OhMyPi
        | ProviderKind::Antigravity => {
            let binary = crate::model::provider_probe(provider, binary_override)
                .path
                .ok_or_else(|| {
                    anyhow!(tr!(
                        "errors.provider_not_installed",
                        provider = provider.display_name()
                    ))
                })?;
            if provider == ProviderKind::Grok {
                return fetch_grok_plan_usage(&binary).map(Some);
            }
            if provider == ProviderKind::Antigravity {
                return antigravity(&binary, version).map(Some);
            }
            let mut cmd = crate::command_env::command(binary);
            cmd.current_dir(home()?).env("NO_COLOR", "1").arg("usage");
            if provider == ProviderKind::OhMyPi {
                cmd.args(["--json", "--redact", "--no-extensions"]);
            }
            let out = crate::command_env::run_capture(&mut cmd, Duration::from_secs(25))?;
            ensure!(
                out.status.success(),
                "{}",
                tr!("quota.cli_failed", provider = provider.command())
            );
            if provider == ProviderKind::Amp {
                let report = if out.stdout.iter().all(u8::is_ascii_whitespace) {
                    &out.stderr
                } else {
                    &out.stdout
                };
                parse_amp(&String::from_utf8_lossy(report)).map(Some)
            } else {
                parse_omp(&serde_json::from_slice(&out.stdout)?)
            }
        }
        ProviderKind::Kimi => kimi(),
        ProviderKind::Cursor => cursor(),
        ProviderKind::DeepSeek => deepseek(),
        ProviderKind::Fx => fx(),
        ProviderKind::Pi => pi(),
    }
}

fn home() -> anyhow::Result<PathBuf> {
    dirs::home_dir().context(tr!("usage_error.no_home_directory"))
}

fn env(name: &str) -> Option<String> {
    crate::command_env::cached_login_shell_variable(name.as_ref())
        .or_else(|| std::env::var_os(name))
        .and_then(|s| s.into_string().ok())
        .filter(|s| !s.is_empty())
}

fn json_file(path: &Path) -> anyhow::Result<Value> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context(tr!("usage_error.invalid_json")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.into()),
    }
}

fn request(
    provider: ProviderKind,
    url: &str,
    token: &str,
    body: Option<&Value>,
    extra: &[String],
) -> anyhow::Result<Value> {
    let mut headers = vec![
        format!("Authorization: Bearer {token}"),
        "Accept: application/json".into(),
    ];
    headers.extend_from_slice(extra);
    let (status, response) = http_request(url, &headers, body)?;
    match status {
        200 => serde_json::from_str(&response).context(tr!("usage_error.invalid_json")),
        401 | 403 => bail!(tr!(
            "usage_error.signin_cannot_read",
            provider = provider.display_name(),
            status = status
        )),
        429 => bail!(tr!("usage_error.rate_limited")),
        _ => bail!(tr!("usage_error.http_status", status = status)),
    }
}

fn plan(windows: Vec<PlanWindow>, balances: Vec<PlanBalance>) -> anyhow::Result<PlanUsage> {
    ensure!(
        !windows.is_empty() || !balances.is_empty(),
        "{}",
        tr!("quota.no_values")
    );
    Ok(PlanUsage {
        banked_resets: Vec::new(),
        plan_label: None,
        windows,
        balances,
    })
}

fn window(id: &str, label: String, percent: f64, resets_at: Option<i64>) -> PlanWindow {
    PlanWindow {
        id: id.into(),
        label,
        label_kind: None,
        percent: percent.clamp(0., 100.),
        resets_at,
    }
}

fn kimi() -> anyhow::Result<Option<PlanUsage>> {
    let dir = env("KIMI_CODE_HOME")
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".kimi-code"));
    let auth = json_file(&dir.join("credentials/kimi-code.json"))?;
    let Some(token) = auth["access_token"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| env("KIMI_CODE_API_KEY"))
    else {
        return Ok(None);
    };
    let region =
        env("KIMI_CODE_REGION").or_else(|| std::fs::read_to_string(dir.join("region")).ok());
    let url = if region.as_deref().map(str::trim) == Some("global") {
        "https://api.kimi.ai/coding/v1/usages"
    } else {
        "https://api.kimi.com/coding/v1/usages"
    };
    let body = request(ProviderKind::Kimi, url, &token, None, &[])?;
    let mut windows = Vec::new();
    for (key, label_kind) in [
        (
            "limit_5h",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Hours { count: 5 },
                scope: None,
                prefix: None,
            },
        ),
        (
            "limit_7d",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Weekly,
                scope: None,
                prefix: None,
            },
        ),
        (
            "limit_month_total",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Monthly,
                scope: None,
                prefix: None,
            },
        ),
        ("limit_month_code", PlanWindowLabel::MonthlyCode),
    ] {
        let limit = &body["usages"][key];
        if let Some(used) = number(&limit["used_ratio"]) {
            windows.push(PlanWindow::with_label_kind(
                key,
                label_kind,
                used * 100.,
                parse_reset(limit.get("reset_time")),
            ));
        }
    }
    plan(windows, vec![]).map(Some)
}

fn cursor() -> anyhow::Result<Option<PlanUsage>> {
    #[cfg(target_os = "macos")]
    let dir = home()?.join(".cursor");
    #[cfg(target_os = "windows")]
    let dir = dirs::config_dir()
        .context("missing configuration directory")?
        .join("Cursor");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let dir = dirs::config_dir()
        .context("missing configuration directory")?
        .join("cursor");
    let auth = json_file(&dir.join("auth.json"))?;
    let token = auth["accessToken"].as_str().map(str::to_owned);
    #[cfg(target_os = "macos")]
    let token = match keychain("cursor-access-token", "cursor-user")? {
        Some(key) => Some(key),
        None => token,
    };
    let Some(token) = token else {
        return Ok(None);
    };
    let body = request(
        ProviderKind::Cursor,
        "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
        &token,
        Some(&json!({})),
        &["Connect-Protocol-Version: 1".into()],
    )?;
    let reset = number(&body["billingCycleEnd"]).map(|ms| (ms / 1000.) as i64);
    let mut windows = Vec::new();
    if let Some(used) = number(&body["planUsage"]["totalPercentUsed"]) {
        windows.push(PlanWindow::with_label_kind(
            "totalPercentUsed",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Monthly,
                scope: None,
                prefix: None,
            },
            used,
            reset,
        ));
    }
    for (key, label) in [("autoPercentUsed", "Auto"), ("apiPercentUsed", "API")] {
        if let Some(used) = number(&body["planUsage"][key]) {
            windows.push(window(key, label.into(), used, reset));
        }
    }
    plan(windows, vec![]).map(Some)
}

fn parse_semver_triplet(text: &str) -> Option<[u32; 3]> {
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+')) {
        let candidate = token.trim_start_matches(['v', 'V']);
        let core = candidate.split(['-', '+']).next().unwrap_or(candidate);
        let mut parts = core.split('.');
        let (Some(major), Some(minor), Some(patch), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(major), Ok(minor), Ok(patch)) = (
            major.parse::<u32>(),
            minor.parse::<u32>(),
            patch.parse::<u32>(),
        ) {
            return Some([major, minor, patch]);
        }
    }
    None
}

fn antigravity(binary: &Path, known_version: Option<&str>) -> anyhow::Result<PlanUsage> {
    // Before 1.1.11 a slash command in print mode could be sent to a model.
    // Reuse the cached CLI version when available to avoid spawning an extra
    // `--version` subprocess on every poll.
    let parsed_version = known_version.and_then(parse_semver_triplet).or_else(|| {
        let out = crate::command_env::run_capture(
            crate::command_env::command(binary).arg("--version"),
            Duration::from_secs(5),
        )
        .ok()?;
        out.status
            .success()
            .then(|| parse_semver_triplet(&String::from_utf8_lossy(&out.stdout)))
            .flatten()
    });
    ensure!(
        parsed_version.is_some_and(|version| version >= [1, 1, 11]),
        "{}",
        tr!("quota.agy_version")
    );
    let mut command = crate::command_env::command(binary);
    command
        .current_dir(std::env::temp_dir())
        .env("BROWSER", "false")
        .args([
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            "25s",
        ]);
    let out = crate::command_env::run_capture(&mut command, Duration::from_secs(30))?;
    ensure!(out.status.success(), "{}", tr!("quota.agy_failed"));
    parse_agy(&serde_json::from_slice(&out.stdout)?)
}

fn parse_agy(data: &Value) -> anyhow::Result<PlanUsage> {
    ensure!(
        data["status"] == "SUCCESS"
            && data.pointer("/command/name").and_then(Value::as_str) == Some("usage"),
        "{}",
        tr!("quota.agy_failed")
    );
    let mut windows = Vec::new();
    for group in data
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            if bucket["disabled"] == true {
                continue;
            }
            let Some(remaining) = number(&bucket["remaining_fraction"]) else {
                continue;
            };
            let Some(id) = bucket["id"].as_str() else {
                continue;
            };
            let group = group["name"].as_str().unwrap_or("Antigravity");
            let label = bucket["window"]
                .as_str()
                .or_else(|| bucket["name"].as_str())
                .unwrap_or(id);
            windows.push(window(
                id,
                format!("{group} · {label}"),
                100. * (1. - remaining),
                parse_reset(bucket.get("reset_time")),
            ));
        }
    }
    plan(windows, vec![])
}

#[cfg(target_os = "macos")]
fn keychain(service: &str, account: &str) -> anyhow::Result<Option<String>> {
    let mut command = crate::command_env::plain_command("/usr/bin/security");
    command.args(["find-generic-password", "-s", service, "-a", account, "-w"]);
    let out = crate::command_env::run_capture(&mut command, Duration::from_secs(10))?;
    if out.status.code() == Some(44) {
        return Ok(None);
    }
    ensure!(
        out.status.success(),
        "{}",
        tr!("usage_error.keychain_item_missing", service = service)
    );
    Ok(Some(String::from_utf8(out.stdout)?.trim().to_owned()))
}

fn fx() -> anyhow::Result<Option<PlanUsage>> {
    let key = env("AI_GATEWAY_API_KEY");
    #[cfg(target_os = "macos")]
    let key = match key {
        None if env("FX_DISABLE_KEYCHAIN").is_none() => match env("USER") {
            Some(user) => keychain("FX_AI_GATEWAY_API_KEY", &user)?,
            None => None,
        },
        other => other,
    };
    #[cfg(not(target_os = "macos"))]
    let key = match key {
        Some(key) => Some(key),
        None => {
            let dir = env("FX_HOME")
                .map(PathBuf::from)
                .unwrap_or(home()?.join(".fx"));
            match std::fs::read_to_string(dir.join("api-key")) {
                Ok(key) => Some(key.trim().to_owned()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            }
        }
    };
    let Some(key) = key else {
        return Ok(None);
    };
    if env("AI_GATEWAY_BASE_URL").is_some_and(|url| {
        !matches!(
            url.trim_end_matches('/'),
            "https://ai-gateway.vercel.sh" | "https://ai-gateway.vercel.sh/v1"
        )
    }) {
        return Ok(None);
    }
    let data = request(
        ProviderKind::Fx,
        "https://ai-gateway.vercel.sh/v1/credits",
        &key,
        None,
        &[],
    )?;
    let remaining = number(&data["balance"]).context(tr!("quota.no_values"))?;
    plan(
        vec![],
        vec![PlanBalance {
            label: "Vercel AI Gateway".into(),
            currency: "USD".into(),
            remaining,
        }],
    )
    .map(Some)
}

fn yaml_file(path: &Path) -> anyhow::Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            serde_saphyr::from_str(&s).map_err(|_| anyhow!("invalid YAML in {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.into()),
    }
}

fn deepseek() -> anyhow::Result<Option<PlanUsage>> {
    let dir = env("DSH_HOME")
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".dsh"));
    let cfg = yaml_file(&dir.join("settings.yaml"))?;
    let route = &cfg["llm-deepseek"];
    let official = |url: &str| {
        matches!(
            url.trim_end_matches('/'),
            "https://api.deepseek.com"
                | "https://api.deepseek.com/v1"
                | "https://api.deepseek.com/anthropic"
        )
    };
    let compatible = |v: &Value| {
        v.get("baseURL")
            .is_none_or(|u| u.as_str().is_some_and(official))
            && v.get("apiKeyEnv")
                .is_none_or(|key| key == "DEEPSEEK_API_KEY")
    };
    if !compatible(route) || env("DEEPSEEK_BASE_URL").is_some_and(|u| !official(&u)) {
        return Ok(None);
    }
    if let Ok(entries) = std::fs::read_dir(dir.join("profiles")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(patch) = yaml_file(&path.join("cordis.patch.yml")) else {
                continue;
            };
            if patch.as_array().into_iter().flatten().any(|e| {
                e["id"].as_str().is_some_and(|id| id.contains("deepseek"))
                    && !compatible(&e["config"])
            }) {
                return Ok(None);
            }
        }
    }
    let auth = yaml_file(&dir.join(".credentials.yaml"))?;
    let key = if auth["version"] == 1 {
        auth.pointer("/refs/DEEPSEEK_API_KEY")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| env("DEEPSEEK_API_KEY"))
    } else {
        env("DEEPSEEK_API_KEY").or_else(|| auth["DEEPSEEK_API_KEY"].as_str().map(str::to_owned))
    };
    let Some(key) = key else { return Ok(None) };
    let data = request(
        ProviderKind::DeepSeek,
        "https://api.deepseek.com/user/balance",
        &key,
        None,
        &[],
    )?;
    let mut balances = Vec::new();
    for account in data["balance_infos"].as_array().into_iter().flatten() {
        let Some(currency) = account["currency"].as_str() else {
            continue;
        };
        for (key, label) in [
            ("total_balance", "DeepSeek"),
            ("granted_balance", "Granted balance"),
            ("topped_up_balance", "Topped-up balance"),
        ] {
            if let Some(remaining) = number(&account[key]) {
                balances.push(PlanBalance {
                    label: label.into(),
                    currency: currency.into(),
                    remaining,
                });
            }
        }
    }
    plan(vec![], balances).map(Some)
}

fn pi() -> anyhow::Result<Option<PlanUsage>> {
    let dir = env("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".pi/agent"));
    let auth = json_file(&dir.join("auth.json"))?;
    let mut combined = PlanUsage {
        plan_label: None,
        windows: Vec::new(),
        balances: Vec::new(),
        banked_resets: Vec::new(),
    };
    let mut failure = None;
    for name in ["anthropic", "openai-codex"] {
        let login = &auth[name];
        let Some(token) = login["access"]
            .as_str()
            .filter(|_| login["type"] == "oauth")
        else {
            continue;
        };
        let result = if name == "anthropic" {
            claude_usage_with_credentials(
                OauthCredentials {
                    access_token: token.into(),
                    subscription_type: None,
                    rate_limit_tier: None,
                },
                None,
            )
        } else {
            codex_usage_with_token(token, login["accountId"].as_str())
        };
        match result {
            Ok(usage) => {
                for mut lane in usage.windows {
                    lane.id = format!("{name}:{}", lane.id);
                    lane.label_kind = lane.label_kind.map(|kind| kind.with_prefix(name));
                    lane.label = format!("{name} · {}", lane.label);
                    combined.windows.push(lane);
                }
                combined.balances.extend(usage.balances);
                combined.banked_resets.extend(usage.banked_resets);
            }
            Err(error) => failure = Some(error),
        }
    }
    if !combined.has_quota() {
        return failure.map_or(Ok(None), Err);
    }
    Ok(Some(combined))
}

fn parse_omp(data: &Value) -> anyhow::Result<Option<PlanUsage>> {
    let reports = data["reports"].as_array().context(tr!("quota.no_values"))?;
    if reports.is_empty() {
        return Ok(None);
    }
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    for report in reports {
        let provider = report["provider"].as_str().unwrap_or("OMP");
        let account = ["email", "accountId", "projectId"]
            .iter()
            .find_map(|k| report["metadata"][*k].as_str())
            .unwrap_or("");
        for limit in report["limits"].as_array().into_iter().flatten() {
            let Some(name) = limit["label"].as_str() else {
                continue;
            };
            let label = format!(
                "{} · {name}",
                [provider, account]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let amount = &limit["amount"];
            let capacity = number(&amount["limit"]).filter(|n| *n > 0.);
            let used = number(&amount["usedFraction"])
                .or_else(|| Some(1. - number(&amount["remainingFraction"])?))
                .or_else(|| Some(number(&amount["used"])? / capacity?))
                .or_else(|| Some(1. - number(&amount["remaining"])? / capacity?));
            if amount["unit"] == "usd"
                && let Some(remaining) = number(&amount["remaining"])
            {
                balances.push(PlanBalance {
                    label: label.clone(),
                    currency: "USD".into(),
                    remaining,
                });
            }
            if let Some(used) = used {
                windows.push(window(
                    &format!(
                        "{provider}:{account}:{}",
                        limit["id"].as_str().unwrap_or(name)
                    ),
                    label,
                    used * 100.,
                    number(&limit["window"]["resetsAt"]).map(|ms| (ms / 1000.) as i64),
                ));
            }
        }
    }
    plan(windows, balances).map(Some)
}

fn parse_amp(text: &str) -> anyhow::Result<PlanUsage> {
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    for line in text.lines() {
        let clean = line.replace("**", "").replace(',', "");
        let Some((label, value)) = clean.trim().split_once(": ") else {
            continue;
        };
        let mut words = value.split_whitespace();
        let first = words.next().unwrap_or("");
        if label == "Individual credits" || label.starts_with("Workspace ") {
            if let Some(remaining) = first
                .strip_prefix('$')
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|f| f.is_finite())
            {
                balances.push(PlanBalance {
                    label: label.into(),
                    currency: "USD".into(),
                    remaining,
                });
            }
        } else if label == "Amp Free" {
            let remaining = first
                .strip_suffix('%')
                .and_then(|v| v.parse::<f64>().ok())
                .or_else(|| {
                    let (left, cap) = first.strip_prefix('$')?.split_once("/$")?;
                    let cap = cap.parse::<f64>().ok().filter(|v| *v > 0.)?;
                    Some(left.parse::<f64>().ok()? * 100. / cap)
                });
            if let Some(left) = remaining.filter(|f| f.is_finite()) {
                windows.push(window("free", label.into(), 100. - left, None));
            }
        } else if label.starts_with("Amp ") && label.ends_with(" Tier") {
            if let Some((left, tail)) = value
                .strip_prefix("agent usage $")
                .and_then(|v| v.split_once(" of $"))
                && let (Ok(left), Some(cap)) = (
                    left.parse::<f64>(),
                    tail.split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| *v > 0.),
                )
            {
                windows.push(window(label, label.into(), 100. * (1. - left / cap), None));
            }
        } else if label.starts_with("Amp ") && label.ends_with(" Subscription") {
            for (kind, part) in ["other", "orb"].into_iter().zip(value.split(" and ")) {
                if let Some(left) = part.split('%').next().and_then(|s| s.parse::<f64>().ok()) {
                    windows.push(window(
                        &format!("{label}:{kind}"),
                        format!("{label} · {kind}"),
                        100. - left,
                        None,
                    ));
                }
            }
        }
    }
    plan(windows, balances)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_triplet_extracts_prefixed_and_prerelease_versions() {
        assert_eq!(parse_semver_triplet("1.1.11"), Some([1, 1, 11]));
        assert_eq!(parse_semver_triplet("agy v1.2.3-beta.1\n"), Some([1, 2, 3]));
        assert_eq!(parse_semver_triplet("Antigravity CLI 1.1.10"), Some([1, 1, 10]));
        assert_eq!(parse_semver_triplet("1.1"), None);
    }

    #[test]
    fn quota_readers_keep_units_and_skip_absent_measurements() {
        let usage=parse_amp("Amp Free: $6/$10 remaining\nIndividual credits: $12.50 remaining\nWorkspace Services: usage paid by your enterprise").unwrap();
        assert_eq!(usage.windows[0].percent, 40.);
        assert_eq!(usage.balances.len(), 1);
        assert_eq!(usage.balances[0].remaining, 12.5);
        assert_eq!(usage.balances[0].currency, "USD");
        let usage=parse_agy(&json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini","buckets":[
            {"id":"5h","remaining_fraction":0.25,"window":"5h"},
            {"id":"weekly","window":"weekly"},
            {"id":"old","remaining_fraction":0,"disabled":true}
        ]}]}}})).unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].percent, 75.);
        let usage=parse_omp(&json!({"reports":[{"provider":"p","limits":[
            {"label":"Daily","id":"daily","amount":{"remaining":0,"limit":10},"window":{"resetsAt":1800000000000i64}},
            {"label":"Wallet","amount":{"unit":"usd","remaining":5.5}},
            {"label":"Unknown","amount":{"limit":10}}
        ]}]})).unwrap().unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].percent, 100.);
        assert_eq!(usage.windows[0].resets_at, Some(1800000000));
        assert_eq!(usage.balances[0].remaining, 5.5);
        assert!(parse_omp(&json!({"reports":[]})).unwrap().is_none());
    }
}
