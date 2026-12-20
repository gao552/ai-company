//! The ACP process is an inference client. In isolated runs only the server can
//! dispatch employee actions. DSH's Windows write sandbox does not fence reads.
use super::acp::AcpLaunchSpec;
use anyhow::{ensure, Context, Result};
use std::{env, fs, path::Path};
use tokio::process::Command;

pub(crate) fn enabled() -> bool {
    env::var_os("AI_COMPANY_EXECUTION_EPOCH").is_some_and(|value| !value.is_empty())
}

// Verified against the dsh-base + dsh-acp-app bundles in DSH 0.3.0-rc.4.
// The native registry distinguishes an omitted allow list (all) from [] (none).
// Its get and getAll methods both enforce this list, even for plugin additions.
const DISABLED: &[&str] = &[
    "tool-registry-ptc",
    "tool-fs",
    "tool-fs-search",
    "tool-pwsh",
    "tool-bash",
    "tool-jobs",
    "tool-web",
    "tool-agent-team",
    "tool-subagent",
    "tool-subagent-control",
    "tool-subagent-fork",
    "tool-workflow",
    "tool-skill",
    "tool-goal",
    "tool-todo",
    "tool-plugin-manager",
    "plugin-manager",
    "hmr",
    "config-editor",
    "settings",
    "agent-preset-registry",
    "agent-instructions",
    "skill-filesystem",
    "upstream-skills",
    "mcp-resources",
    "plan-mode",
    "workflow-ptc",
    "ptc-runtime",
    "subagent-spawn-in-process",
    "subagent-fork-in-process",
    "web-fetch-http",
    "web-search-deepseek",
    "web-deepseek-api",
    "web",
    "session-telemetry-otel",
    "otel",
];

pub(crate) fn patch() -> String {
    let mut yaml = String::from(
        "- id: tool-registry-native\n  disabled: false\n  config:\n    allow: []\n\
         - id: sandbox-policy\n  config:\n    mode: read-only\n\
         - id: approval\n  config:\n    policy: ask\n",
    );
    for id in DISABLED {
        yaml.push_str(&format!("- id: {id}\n  disabled: true\n"));
    }
    yaml
}

// The DSH launcher also loads environment files and profile overlays from
// disk. Only accept the standard, empty, launcher-generated ACP profile under
// a server-owned home. Employee input directories must never be launch roots.
fn check_profile(cwd: &Path, home: &Path) -> Result<()> {
    ensure!(
        cwd.is_absolute() && home.is_absolute(),
        "ACP paths must be absolute"
    );
    let acp = home.join("profiles/acp");
    for path in [
        cwd.join(".env"),
        home.join(".env"),
        home.join("cordis.patch.yml"),
        home.join("node_modules"),
        home.join("profiles/node_modules"),
        acp.join("node_modules"),
    ] {
        ensure!(
            matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "unexpected ACP environment or plugin overlay"
        );
    }
    let patch = acp.join("cordis.patch.yml");
    if patch.try_exists()? {
        let content = fs::read_to_string(patch)?;
        let mut lines = content
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'));
        ensure!(
            lines.next() == Some("[]") && lines.next().is_none(),
            "unexpected ACP profile patch"
        );
    }
    let manifest = acp.join("package.json");
    if manifest.try_exists()? {
        let profile: serde_json::Value = serde_json::from_slice(&fs::read(manifest)?)?;
        ensure!(
            profile
                == serde_json::json!({
                    "name": "dsh-profile-acp",
                    "private": true,
                    "dependencies": {},
                    "dsh": {"profile": {"bundles": ["@deepseek-ai/dsh-base", "@deepseek-ai/dsh-acp-app"]}}
                }),
            "unexpected ACP bundle manifest"
        );
    }
    Ok(())
}

pub(crate) fn configure(cmd: &mut Command, spec: &AcpLaunchSpec) -> Result<()> {
    ensure!(
        spec.program.is_absolute(),
        "isolated ACP needs an absolute executable"
    );
    let home = spec
        .env
        .iter()
        .find_map(|(key, value)| (key == "DSH_HOME").then(|| Path::new(value)))
        .context("isolated ACP needs a private DSH_HOME")?;
    check_profile(&spec.cwd, home)?;
    let temp = home.join("tmp");
    fs::create_dir_all(&temp)?;
    cmd.env_clear();
    #[cfg(windows)]
    {
        let root = env::var_os("SystemRoot").context("SystemRoot missing")?;
        cmd.env("SystemRoot", &root)
            .env("WINDIR", &root)
            .env("PATH", Path::new(&root).join("System32"))
            .env("USERPROFILE", home)
            .env("APPDATA", home.join("roaming"))
            .env("LOCALAPPDATA", home.join("local"));
    }
    #[cfg(not(windows))]
    cmd.env("PATH", "/usr/bin:/bin");
    cmd.env("HOME", home)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("TMPDIR", &temp)
        .env("DSH_HOME", home)
        .env("DSH_AGENTS_HOME", home.join("agents"))
        .env("DSH_PERMISSION_MODE", "read-only")
        .env("DSH_TELEMETRY_DISABLED", "1");
    for (key, value) in &spec.env {
        if matches!(
            key.as_str(),
            "ELECTRON_RUN_AS_NODE" | "DSH_RUNTIME_BASE_URL" | "DSH_RUNTIME_API_KEY"
        ) {
            cmd.env(key, value);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_denies_all_native_calls_and_disables_host_integrations() {
        let yaml = patch();
        assert!(
            yaml.contains("tool-registry-native\n  disabled: false\n  config:\n    allow: []\n")
        );
        for id in [
            "tool-fs",
            "tool-fs-search",
            "tool-bash",
            "tool-pwsh",
            "tool-web",
            "tool-jobs",
            "tool-registry-ptc",
            "agent-instructions",
            "plugin-manager",
        ] {
            assert!(yaml.contains(&format!("- id: {id}\n  disabled: true\n")));
        }
        assert!(!yaml.contains("danger-full-access"));
    }

    #[test]
    fn only_the_model_route_and_private_runtime_environment_survive() {
        let home = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let spec = AcpLaunchSpec {
            program: env::current_exe().unwrap(),
            args: vec![],
            cwd: home.clone(),
            env: vec![
                ("DSH_HOME".into(), home.to_string_lossy().into_owned()),
                ("DSH_PERMISSION_MODE".into(), "danger-full-access".into()),
                ("DSH_RUNTIME_BASE_URL".into(), "http://127.0.0.1".into()),
                ("PGPASSWORD".into(), "must-not-pass".into()),
                ("NODE_OPTIONS".into(), "must-not-pass".into()),
            ],
            env_remove: vec![],
            allow_permissions: true,
            reasoning_effort: None,
            step_timeout: std::time::Duration::from_secs(30),
        };
        let mut cmd = Command::new(&spec.program);
        cmd.env("DATABASE_URL", "must-not-pass");
        configure(&mut cmd, &spec).unwrap();
        let vars: std::collections::HashMap<_, _> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert_eq!(vars["DSH_PERMISSION_MODE"], "read-only");
        assert_eq!(vars["DSH_RUNTIME_BASE_URL"], "http://127.0.0.1");
        for key in ["DATABASE_URL", "PGPASSWORD", "NODE_OPTIONS"] {
            assert!(!vars.contains_key(key));
        }
        fs::write(home.join(".env"), "UNEXPECTED=1").unwrap();
        assert!(configure(&mut cmd, &spec).is_err());
        fs::remove_dir_all(home).unwrap();
    }
}
