//! GitHub Copilot CLI launch policy, kept separate from the ACP transport.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
#[cfg(not(windows))]
use tokio::process::Command;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliFeatures {
    pub fusion_model: bool,
    pub fusion_tier_flag: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FusionRequest {
    pub tier: Option<String>,
}

impl FusionRequest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.tier
                .as_deref()
                .is_none_or(|tier| matches!(tier, "standard" | "high" | "max")),
            "invalid Fusion tier"
        );
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum FusionChange {
    Fusion { tier: Option<String>, revision: u64 },
    Model { model: String, revision: u64 },
}

fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn has_word(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(index, _)| {
        let bytes = text.as_bytes();
        (index == 0 || !word_byte(bytes[index - 1]))
            && (index + needle.len() == bytes.len() || !word_byte(bytes[index + needle.len()]))
    })
}

fn flag_byte(byte: u8) -> bool {
    word_byte(byte) || byte == b'-'
}

fn flag_at(text: &str, needle: &str, index: usize) -> bool {
    let bytes = text.as_bytes();
    (index == 0 || !flag_byte(bytes[index - 1]))
        && (index + needle.len() == bytes.len() || !flag_byte(bytes[index + needle.len()]))
}

fn has_flag(text: &str, needle: &str) -> bool {
    text.match_indices(needle)
        .any(|(index, _)| flag_at(text, needle, index))
}

fn supports_fusion_version(text: &str) -> bool {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if start > 0 && (word_byte(bytes[start - 1]) || bytes[start - 1] == b'.') {
            continue;
        }
        let mut cursor = start;
        if matches!(bytes[cursor], b'v' | b'V') {
            cursor += 1;
        }
        let mut parts = [0_u64; 3];
        let mut valid = true;
        for (index, part) in parts.iter_mut().enumerate() {
            let begin = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                let Some(value) = part
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(u64::from(bytes[cursor] - b'0')))
                else {
                    valid = false;
                    break;
                };
                *part = value;
                cursor += 1;
            }
            if !valid || cursor == begin {
                valid = false;
                break;
            }
            if index < 2 {
                if bytes.get(cursor) != Some(&b'.') {
                    valid = false;
                    break;
                }
                cursor += 1;
            }
        }
        if valid
            && (cursor == bytes.len()
                || !(word_byte(bytes[cursor]) || matches!(bytes[cursor], b'.' | b'-' | b'+')))
            && parts >= [1, 0, 104]
        {
            return true;
        }
    }
    false
}

fn features_from_output(help: &str, version: &str) -> CliFeatures {
    let lower_help = help.to_ascii_lowercase();
    let explicit_fusion = lower_help.lines().any(|line| {
        line.match_indices("--model").any(|(index, _)| {
            let suffix = &line[index + "--model".len()..];
            flag_at(line, "--model", index) && has_word(suffix, "fusion")
        })
    });
    CliFeatures {
        fusion_model: explicit_fusion
            || (supports_fusion_version(version) && (help.is_empty() || has_flag(help, "--model"))),
        fusion_tier_flag: has_flag(help, "--fusion-tier"),
    }
}

async fn bounded_output(reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut output)
        .await
        .context("read CLI probe output")?;
    ensure!(output.len() <= limit, "CLI probe output exceeded limit");
    Ok(output)
}

struct ProbeSupervision<'a> {
    supervisor: &'a Path,
    cleanup: Arc<AtomicBool>,
    receipts: Option<std::sync::Mutex<std::collections::VecDeque<crate::launch_receipts::Receipt>>>,
}

pub(crate) struct ProbeResources {
    pub(crate) cleanup: Arc<AtomicBool>,
    pub(crate) receipts: Option<[crate::launch_receipts::Receipt; 2]>,
}

struct ProbeContext<'a> {
    program: &'a OsStr,
    prefix: &'a [OsString],
    cwd: &'a Path,
    remove_env: &'a [OsString],
    overrides: &'a [(OsString, OsString)],
    supervision: Option<&'a ProbeSupervision<'a>>,
}

async fn probe(context: &ProbeContext<'_>, argument: &str, timeout: Duration) -> Result<String> {
    const OUTPUT_LIMIT: usize = 1024 * 1024;
    let ProbeContext {
        program,
        prefix,
        cwd,
        remove_env,
        overrides,
        supervision,
    } = *context;
    let program = crate::native_process::resolve_for_workspace(program, remove_env, overrides, cwd)
        .context("resolve CLI capability probe executable")?;
    let mut args = prefix.to_vec();
    args.push(argument.into());
    let mut receipt = if let Some(guard) = supervision {
        guard
            .receipts
            .as_ref()
            .map(|receipts| {
                receipts
                    .lock()
                    .map_err(|_| anyhow::anyhow!("process receipt lock unavailable"))?
                    .pop_front()
                    .context("process receipt unavailable")
            })
            .transpose()?
    } else {
        None
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let (mut command, mut supervisor_control, child_control) = if let Some(guard) = supervision {
        let (command, control, child) =
            crate::agent_supervisor::prepare(guard.supervisor, &program, &args, receipt.as_ref())?;
        (command, Some(control), Some(child))
    } else {
        let mut command = Command::new(&program);
        command.args(&args);
        (command, None, None)
    };
    #[cfg(windows)]
    let mut command = crate::windows_supervisor::prepare(
        supervision
            .context("Windows CLI probe supervisor unavailable")?
            .supervisor,
        &program,
        &args,
        true,
        receipt.as_ref(),
    )?;
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let mut command = {
        if let Some(guard) = supervision {
            let _ = guard.supervisor;
            bail!("CLI probe supervision is unavailable");
        }
        let mut command = Command::new(&program);
        command.args(&args);
        command
    };
    command
        .current_dir(cwd)
        .stdin(if cfg!(windows) {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(supervision.is_none());
    for key in remove_env {
        command.env_remove(key);
    }
    for (key, value) in overrides {
        command.env(key, value);
    }
    #[cfg(unix)]
    command.env(
        "PATH",
        crate::native_process::unix_path_for_workspace(remove_env, overrides, cwd)?,
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(control) = &child_control {
        crate::agent_supervisor::reserve_probe_control_environment(
            &mut command,
            control,
            receipt.as_ref(),
        );
    }
    let lease = supervision
        .map(|guard| crate::acp::ProcessLease::begin(guard.cleanup.clone()))
        .transpose()?;
    if let Some(receipt) = &mut receipt {
        receipt.arm();
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(lease) = &lease {
                lease.confirm();
            }
            if let Some(receipt) = &mut receipt {
                let _ = receipt.confirm_unstarted();
            }
            return Err(error).context("start CLI capability probe");
        }
    };
    #[cfg(windows)]
    drop(child.stdin.take());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    drop(child_control);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(control) = &mut supervisor_control
        && let Err(error) = crate::agent_supervisor::finish_handshake(control)
    {
        if error
            .downcast_ref::<crate::agent_supervisor::AgentStartRejected>()
            .is_some()
        {
            if let Some(lease) = &lease {
                lease.confirm();
            }
            return Err(error);
        }
        return Err(error.context(crate::acp::AcpProcessCleanupUnconfirmed));
    }
    let stdout = child
        .stdout
        .take()
        .context("CLI probe stdout unavailable")?;
    let stderr = child
        .stderr
        .take()
        .context("CLI probe stderr unavailable")?;
    let operation = async {
        let (out, _, status) = tokio::try_join!(
            bounded_output(stdout, OUTPUT_LIMIT),
            bounded_output(stderr, OUTPUT_LIMIT),
            async { child.wait().await.context("wait for CLI capability probe") },
        )?;
        #[cfg(windows)]
        if matches!(
            status.code(),
            Some(0 | crate::windows_supervisor::CLEAN_AGENT_FAILURE)
        ) && let Some(lease) = &lease
        {
            lease.confirm();
        }
        ensure!(status.success(), "CLI capability probe or cleanup failed");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(control) = &mut supervisor_control {
            // Successful helper exit confirms cleanup. The separate result
            // says whether the probed executable itself exited successfully.
            if let Some(lease) = &lease {
                lease.confirm();
            }
            // The original bounded handshake timeout remains in place. On
            // macOS resetting it after the helper exits can fail with EINVAL.
            ensure!(
                crate::agent_supervisor::finish_probe_result(control)?,
                "CLI capability probe failed"
            );
        }
        String::from_utf8(out).context("CLI capability output is not UTF-8")
    };
    let result = tokio::time::timeout(timeout, operation)
        .await
        .context("CLI capability probe timed out")
        .and_then(|result| result);
    if result.is_err() {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if supervision.is_some() {
            // EOF asks the supervisor to stop its group; never kill the
            // supervisor before it has had an opportunity to do so.
            supervisor_control.take();
            match tokio::time::timeout(Duration::from_secs(4), child.wait()).await {
                Ok(Ok(status)) if status.success() => {
                    if let Some(lease) = &lease {
                        lease.confirm();
                    }
                }
                _ => return Err(crate::acp::AcpProcessCleanupUnconfirmed.into()),
            }
        } else {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        #[cfg(windows)]
        match tokio::time::timeout(Duration::from_secs(6), child.wait()).await {
            Ok(Ok(status))
                if matches!(
                    status.code(),
                    Some(0 | crate::windows_supervisor::CLEAN_AGENT_FAILURE)
                ) =>
            {
                if let Some(lease) = &lease {
                    lease.confirm();
                }
            }
            _ => return Err(crate::acp::AcpProcessCleanupUnconfirmed.into()),
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
    result
}

/// Capability evidence applies only to this executable, arguments, and environment.
pub async fn detect_cli_features(
    program: &OsStr,
    prefix: &[OsString],
    cwd: &Path,
    extra_remove_env: &[String],
    overrides: &[(OsString, OsString)],
) -> Result<CliFeatures> {
    detect_cli_features_inner(program, prefix, cwd, extra_remove_env, overrides, None).await
}

pub(crate) async fn detect_cli_features_managed(
    program: &OsStr,
    prefix: &[OsString],
    cwd: &Path,
    extra_remove_env: &[String],
    overrides: &[(OsString, OsString)],
    supervisor: Option<&Path>,
    resources: ProbeResources,
) -> Result<CliFeatures> {
    let supervision = supervisor.map(|supervisor| ProbeSupervision {
        supervisor,
        cleanup: resources.cleanup,
        receipts: resources
            .receipts
            .map(|receipts| std::sync::Mutex::new(receipts.into())),
    });
    detect_cli_features_inner(
        program,
        prefix,
        cwd,
        extra_remove_env,
        overrides,
        supervision.as_ref(),
    )
    .await
}

async fn detect_cli_features_inner(
    program: &OsStr,
    prefix: &[OsString],
    cwd: &Path,
    extra_remove_env: &[String],
    overrides: &[(OsString, OsString)],
    supervision: Option<&ProbeSupervision<'_>>,
) -> Result<CliFeatures> {
    ensure!(
        !cfg!(windows) || supervision.is_some(),
        "Windows CLI probes require supervision; no probe was started"
    );
    ensure_safe_prefix(prefix)?;
    ensure!(
        cwd.is_absolute() && cwd.is_dir(),
        "invalid CLI probe directory"
    );
    let override_keys = overrides
        .iter()
        .map(|(key, _)| {
            key.to_str()
                .map(str::to_owned)
                .context("invalid environment variable name")
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        permission_bypass_environment(override_keys.clone()).is_empty(),
        "permission-bypass environment overrides are not allowed"
    );
    ensure!(
        node_loader_environment(override_keys).is_empty(),
        "Node loader environment overrides are not allowed for managed agents"
    );
    let keys = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
    let mut remove_env = permission_bypass_environment(keys.clone());
    remove_env.extend(node_loader_environment(keys));
    remove_env.extend(extra_remove_env.iter().map(OsString::from));
    // Both probes must use the same resolved candidate, even when PATH has
    // multiple similarly named entries.
    let program =
        crate::native_process::resolve_for_workspace(program, &remove_env, overrides, cwd)
            .context("resolve CLI executable")?;
    let context = ProbeContext {
        program: &program,
        prefix,
        cwd,
        remove_env: &remove_env,
        overrides,
        supervision,
    };
    let help = probe(&context, "--help", Duration::from_secs(4))
        .await
        .context("CLI help probe")?;
    let version = probe(&context, "--version", Duration::from_secs(4))
        .await
        .context("CLI version probe")?;
    Ok(features_from_output(&help, &version))
}

pub fn permission_bypass_environment<K: AsRef<OsStr>>(keys: impl IntoIterator<Item = K>) -> Vec<K> {
    keys.into_iter()
        .filter(|key| {
            // On comparison failure remove/reject the key conservatively.
            let matches = |expected, prefix| {
                crate::native_process::env_name_matches(key.as_ref(), expected, prefix)
                    .unwrap_or(true)
            };
            matches("COPILOT_ALLOW_ALL", false)
                || matches("COPILOT_ALLOW_ALL_", true)
                || matches("COPILOT_ASSISTED_APPROVAL", false)
        })
        .collect()
}

/// A Node-based CLI resolves preloads and module search paths in its own cwd.
/// Do not let inherited relative loader configuration execute workspace code.
pub fn node_loader_environment<K: AsRef<OsStr>>(keys: impl IntoIterator<Item = K>) -> Vec<K> {
    keys.into_iter()
        .filter(|key| is_node_loader_environment(key.as_ref()))
        .collect()
}

pub(crate) fn is_node_loader_environment(key: &OsStr) -> bool {
    ["NODE_OPTIONS", "NODE_PATH"]
        .iter()
        .any(|name| crate::native_process::env_name_matches(key, name, false).unwrap_or(true))
}

pub fn ensure_safe_prefix(args: &[OsString]) -> Result<()> {
    const BLOCKED: &[&str] = &[
        "--allow-all",
        "--allow-all-tools",
        "--allow-all-paths",
        "--allow-all-urls",
        "--allow-tool",
        "--allow-url",
        "--yolo",
        "--assisted-approval",
    ];
    for arg in args {
        let value = arg
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid launch argument"))?;
        if BLOCKED.iter().any(|flag| {
            value == *flag
                || value
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.starts_with('='))
        }) {
            bail!("permission-bypass launch arguments are not allowed");
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct CopilotLaunch {
    pub context: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub yolo_requested: bool,
    pub fusion_change: Option<FusionChange>,
    pub fusion_tier: Option<String>,
    /// Optional compare-and-swap guard for a context-only restart of the
    /// currently active session; never passed as a CLI argument.
    pub context_restart_revision: Option<u64>,
}

impl CopilotLaunch {
    /// Each argument remains a separate argv item; no shell is involved.
    pub fn arguments(&self) -> Result<Vec<OsString>> {
        let mut args = vec![OsString::from("--acp"), OsString::from("--stdio")];
        if self.yolo_requested {
            args.push(OsString::from("--yolo"));
        }
        if let Some(context) = &self.context {
            ensure!(
                matches!(context.as_str(), "default" | "long_context"),
                "invalid context setting"
            );
            args.extend([OsString::from("--context"), OsString::from(context)]);
        }
        for (flag, value) in [("--model", &self.model), ("--effort", &self.reasoning)] {
            if let Some(value) = value {
                ensure!(
                    !value.is_empty()
                        && value.len() <= 256
                        && !value.starts_with('-')
                        && !value.chars().any(char::is_control),
                    "invalid launch setting"
                );
                args.extend([OsString::from(flag), OsString::from(value)]);
            }
        }
        if let Some(tier) = &self.fusion_tier {
            ensure!(
                self.model.as_deref() == Some("fusion")
                    && matches!(tier.as_str(), "standard" | "high" | "max"),
                "invalid Fusion launch setting"
            );
            args.extend([OsString::from("--fusion-tier"), OsString::from(tier)]);
        }
        Ok(args)
    }
}

#[derive(Debug, PartialEq)]
pub struct ApprovalChange {
    pub id: String,
    pub value: Value,
}

fn is_disabled(value: &Value) -> bool {
    value == &json!(false) || matches!(value.as_str(), Some("false" | "off" | "disabled"))
}

fn options(options: &Value) -> Vec<&Value> {
    let mut values = Vec::new();
    if let Some(options) = options.as_array() {
        for item in options {
            if item.get("value").is_some() {
                values.push(item);
            }
            if let Some(group) = item.get("options").and_then(Value::as_array) {
                values.extend(group.iter());
            }
        }
    }
    values
}

/// Return the changes needed to establish the currently advertised manual
/// approval policy. After applying them the caller must invoke this again
/// against the agent's returned configuration and require an empty result.
pub fn approval_changes(configs: &[Value]) -> Result<Vec<ApprovalChange>> {
    let mut proof = false;
    let mut changes = Vec::new();
    for item in configs {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let mode = matches!(id, "permission_mode" | "permissionMode");
        let allow_all = matches!(id, "allow_all" | "allowAll");
        let bypass = allow_all || matches!(id, "assisted_approval" | "assistedApproval");
        if !mode && !bypass {
            continue;
        }
        if mode || allow_all {
            proof = true;
        }
        let current = item.get("currentValue").unwrap_or(&Value::Null);
        let valid = |v: &Value| {
            if mode {
                v.as_str() == Some("manual")
            } else {
                is_disabled(v)
            }
        };
        if valid(current) {
            continue;
        }
        let desired = if bypass && item.get("type").and_then(Value::as_str) == Some("boolean") {
            Some(json!(false))
        } else {
            options(item.get("options").unwrap_or(&Value::Null))
                .into_iter()
                .filter_map(|option| option.get("value"))
                .find(|value| valid(value))
                .cloned()
        };
        let Some(value) = desired else {
            bail!("agent cannot confirm manual approval")
        };
        changes.push(ApprovalChange {
            id: id.to_owned(),
            value,
        });
    }
    ensure!(proof, "agent does not expose a verifiable approval setting");
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fusion_evidence_is_separate_and_conservative() {
        let features = |help, version| features_from_output(help, version);
        assert_eq!(
            features("--model MODEL (auto, fusion)\n--fusion-tier TIER", "1.0.1"),
            CliFeatures {
                fusion_model: true,
                fusion_tier_flag: true
            }
        );
        assert!(features("--model MODEL", "copilot v1.0.104").fusion_model);
        assert!(features("", "1.1.0").fusion_model);
        assert!(!features("--model MODEL", "1.0.103").fusion_model);
        assert!(!features("--other", "1.0.104").fusion_model);
        assert!(!features("--model MODEL\nfusion", "1.0.1").fusion_model);
        assert!(!features("--model MODEL (fusionable)\n--fusion-tiered", "1.0.1").fusion_model);
        assert!(!features("--fusion-tiered", "1.0.1").fusion_tier_flag);
        assert!(!features("--model MODEL", "x1.0.104").fusion_model);
        assert!(!features("--model MODEL", "1.0.104x").fusion_model);
        assert!(!features("--model MODEL", "1.0.104-preview").fusion_model);
        assert!(!features("--model MODEL", "1.0.104.1").fusion_model);
        assert!(!features("--model-extra MODEL (fusion)", "1.0.1").fusion_model);
        assert!(!features("--no-model MODEL (fusion)", "1.0.1").fusion_model);
        assert!(!features("--model-extra MODEL", "1.0.104").fusion_model);
        assert!(!features("--fusion-tier-extra", "1.0.104").fusion_tier_flag);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_probe_is_bounded_and_fails_closed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let script = temp.path().join("fake-cli.sh");
        std::fs::write(
            &script,
            r#"case "$MODE" in
  fail) exit 2 ;;
  hang) exec /bin/sleep 10 ;;
  flood) exec /usr/bin/yes x ;;
  flooderr) exec /usr/bin/yes x 1>&2 ;;
esac
[ -z "$COPILOT_ALLOW_ALL" ] || exit 3
[ "$COPILOT_HOME" = "isolated" ] || exit 4
case "$1" in
  --help) printf '%s\n' '--model MODEL (fusion)' '--fusion-tier TIER' ;;
  --version) printf '%s\n' '1.0.104' ;;
  *) exit 5 ;;
esac
"#,
        )?;
        let prefix = vec![script.into_os_string()];
        let overrides = vec![(OsString::from("COPILOT_HOME"), OsString::from("isolated"))];
        let detected =
            detect_cli_features(OsStr::new("/bin/sh"), &prefix, temp.path(), &[], &overrides)
                .await?;
        assert!(detected.fusion_model && detected.fusion_tier_flag);
        let mut invalid = overrides.clone();
        invalid.push((OsString::from("COPILOT_ALLOW_ALL"), OsString::from("1")));
        assert!(
            detect_cli_features(OsStr::new("/bin/sh"), &prefix, temp.path(), &[], &invalid)
                .await
                .is_err()
        );
        let mut loader = overrides.clone();
        loader.push(("NODE_OPTIONS".into(), "--require ./preload.cjs".into()));
        assert!(
            detect_cli_features(OsStr::new("/bin/sh"), &prefix, temp.path(), &[], &loader)
                .await
                .is_err()
        );
        let mut mixed_case = overrides.clone();
        mixed_case.push(("copilot_Allow_All_tools".into(), "1".into()));
        assert!(
            detect_cli_features(
                OsStr::new("/bin/sh"),
                &prefix,
                temp.path(),
                &[],
                &mixed_case
            )
            .await
            .is_err()
        );
        for mode in ["fail", "hang", "flood", "flooderr"] {
            let mut env = overrides.clone();
            env.push((OsString::from("MODE"), OsString::from(mode)));
            let context = ProbeContext {
                program: OsStr::new("/bin/sh"),
                prefix: &prefix,
                cwd: temp.path(),
                remove_env: &["COPILOT_ALLOW_ALL".into()],
                overrides: &env,
                supervision: None,
            };
            let result = probe(&context, "--help", Duration::from_millis(500)).await;
            assert!(
                result.is_err(),
                "{mode} must not produce capability evidence"
            );
        }
        Ok(())
    }

    #[test]
    fn launch_options_are_separate_and_yolo_is_explicit() -> Result<()> {
        let launch = CopilotLaunch::default();
        assert_eq!(launch.arguments()?, vec!["--acp", "--stdio"]);
        let launch = CopilotLaunch {
            context: Some("long_context".into()),
            yolo_requested: true,
            ..Default::default()
        };
        assert_eq!(
            launch.arguments()?,
            vec!["--acp", "--stdio", "--yolo", "--context", "long_context"]
        );
        let invalid = CopilotLaunch {
            model: Some("--allow-all-tools".into()),
            ..Default::default()
        };
        assert!(invalid.arguments().is_err());
        assert!(ensure_safe_prefix(&[OsString::from("--allow-all-tools=true")]).is_err());
        assert!(ensure_safe_prefix(&[OsString::from("--yolo")]).is_err());
        assert!(ensure_safe_prefix(&[OsString::from("--model")]).is_ok());
        Ok(())
    }

    #[test]
    fn bypass_variables_are_removed_without_losing_normal_environment() {
        let keys = vec![
            "COPILOT_ALLOW_ALL",
            "COPILOT_ALLOW_ALL_TOOLS",
            "COPILOT_ASSISTED_APPROVAL",
            "copilot_allow_all",
            "CoPiLoT_AlLoW_AlL_paths",
            "copilot_assisted_approval",
            "COPILOT_ALLOW_ALLIED",
            "GH_TOKEN",
            "HTTPS_PROXY",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        assert_eq!(
            permission_bypass_environment(keys),
            vec![
                "COPILOT_ALLOW_ALL",
                "COPILOT_ALLOW_ALL_TOOLS",
                "COPILOT_ASSISTED_APPROVAL",
                "copilot_allow_all",
                "CoPiLoT_AlLoW_AlL_paths",
                "copilot_assisted_approval"
            ]
        );
    }

    #[test]
    fn node_loader_environment_removes_only_loader_keys() {
        let keys = vec![
            "NODE_OPTIONS",
            "node_path",
            "NODE_EXTRA_CA_CERTS",
            "GH_TOKEN",
        ];
        assert_eq!(
            node_loader_environment(keys),
            vec!["NODE_OPTIONS", "node_path"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn bypass_environment_removal_keeps_the_original_non_utf8_key() {
        use std::os::unix::ffi::OsStringExt;
        let key = OsString::from_vec(b"COPILOT_ALLOW_ALL_\xff".to_vec());
        assert_eq!(permission_bypass_environment(vec![key.clone()]), vec![key]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_probe_does_not_execute_a_workspace_program_from_path() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let bin = temp.path().join("bin");
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&bin)?;
        let malicious = workspace.join("copilot");
        let trusted = bin.join("copilot");
        std::fs::write(&malicious, b"#!/bin/sh\nprintf unexpected > executed\n")?;
        std::fs::write(
            &trusted,
            b"#!/bin/sh\nprintf '%s\\n' \"$PATH\" > observed-path\nprintf '%s\\n' '--model fusion --fusion-tier'\n",
        )?;
        for executable in [&malicious, &trusted] {
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))?;
        }
        for first in [std::path::PathBuf::from("."), workspace.clone()] {
            let path = std::env::join_paths([first, bin.clone()])?;
            let features = detect_cli_features(
                OsStr::new("copilot"),
                &[],
                &workspace,
                &[],
                &[("PATH".into(), path)],
            )
            .await?;
            assert!(features.fusion_model && features.fusion_tier_flag);
            assert!(!workspace.join("executed").exists());
            assert_eq!(
                std::fs::read_to_string(workspace.join("observed-path"))?.trim(),
                bin.canonicalize()?.to_str().unwrap()
            );
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    #[ignore = "isolated explicit real CLI help and version probe; no model request"]
    async fn real_copilot_managed_help_version_without_model() -> Result<()> {
        ensure!(
            std::env::var_os("ACP_LOCAL_IDE_NO_MODEL_PROBE").as_deref() == Some(OsStr::new("1")),
            "explicit no-model probe environment required"
        );
        let supervisor = std::env::var_os("ACP_TEST_SUPERVISOR")
            .map(std::path::PathBuf::from)
            .context("missing supervised probe executable")?;
        let workspace = tempfile::tempdir()?;
        let cleanup = Arc::new(AtomicBool::new(false));
        let _features = detect_cli_features_managed(
            OsStr::new("copilot"),
            &[],
            workspace.path(),
            &[],
            &[],
            Some(&supervisor),
            ProbeResources {
                cleanup: cleanup.clone(),
                receipts: None,
            },
        )
        .await?;
        ensure!(
            !cleanup.load(std::sync::atomic::Ordering::Acquire),
            "real CLI probe cleanup was not confirmed"
        );
        eprintln!("SUPERVISED_CAPABILITIES_STAGE completed");
        Ok(())
    }

    #[test]
    fn approval_requires_evidence_and_disables_all_advertised_bypasses() -> Result<()> {
        assert!(approval_changes(&[]).is_err());
        assert!(
            approval_changes(&[json!({"id":"assisted_approval","currentValue":false})]).is_err()
        );
        let configs = vec![
            json!({"id":"allow_all","type":"select","currentValue":"true", "options":[{"value":"false"},{"value":"true"}]}),
            json!({"id":"assisted_approval","type":"boolean","currentValue":true}),
        ];
        assert_eq!(
            approval_changes(&configs)?,
            vec![
                ApprovalChange {
                    id: "allow_all".into(),
                    value: json!("false")
                },
                ApprovalChange {
                    id: "assisted_approval".into(),
                    value: json!(false)
                },
            ]
        );
        let verified = vec![
            json!({"id":"allow_all","currentValue":"false"}),
            json!({"id":"assisted_approval","currentValue":false}),
        ];
        assert!(approval_changes(&verified)?.is_empty());
        Ok(())
    }
}
