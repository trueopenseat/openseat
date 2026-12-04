//! `server_settings` and the settings endpoints Publisher reads before
//! each deployment (§2).

use crate::error::ConnectError;
use crate::inner::Caller;
use crate::router::ServerInfo;
use openseat_types::api::interpreters::{Interpreters, LIST};
use serde_json::{Value, json};

/// The Connect version this server reports (C14): below `2025.06.0`, so
/// that the Python client deploys once and uploads a plain archive.
pub const CONNECT_VERSION: &str = "2025.05.0";

/// `GET /server_settings`: a fixed object, the same with a key, without
/// one, and with a wrong one.
pub fn server_settings(info: &ServerInfo) -> Value {
    json!({
        "version": CONNECT_VERSION,
        "about": format!("True Open Seat Hub {}, Connect extension", info.hub_version),
        "build": "",
        "license": {
            "allow-apis": true,
            "current-user-execution": false,
            "enable-launcher": false,
            "oauth-integrations": false,
        },
        "runtimes": ["R", "Python", "Quarto"],
        "draft_deploys_enabled": false,
        "git_enabled": false,
        "git_available": false,
        "execution_type": "native",
        "enable_runtime_constraints": false,
        "enable_image_management": false,
        "default_image_selection_enabled": false,
        "default_environment_management_selection": true,
        "default_r_environment_management": true,
        "default_py_environment_management": true,
        "oauth_integrations_enabled": false,
        "authentication": {"name": "True Open Seat Hub", "api_key_auth": true},
    })
}

/// `GET /server_settings/applications`.
pub fn applications(info: &ServerInfo) -> Value {
    let mut access = vec!["acl", "logged_in"];
    if info.public_spaces {
        access.push("all");
    }
    json!({
        "access_types": access,
        "run_as": "",
        "run_as_group": "",
        "run_as_current_user": false,
    })
}

/// The numeric fields Publisher reads of `server_settings/scheduler`; `0`
/// is "no limit" to it.
const SCHEDULER_FIELDS: [&str; 22] = [
    "min_processes",
    "max_processes",
    "max_conns_per_process",
    "load_factor",
    "init_timeout",
    "idle_timeout",
    "min_processes_limit",
    "max_processes_limit",
    "connection_timeout",
    "read_timeout",
    "cpu_request",
    "max_cpu_request",
    "cpu_limit",
    "max_cpu_limit",
    "memory_request",
    "max_memory_request",
    "memory_limit",
    "max_memory_limit",
    "amd_gpu_limit",
    "max_amd_gpu_limit",
    "nvidia_gpu_limit",
    "max_nvidia_gpu_limit",
];

/// `GET /server_settings/scheduler` and `/scheduler/{app_mode}`.
pub fn scheduler() -> Value {
    Value::Object(
        SCHEDULER_FIELDS
            .iter()
            .map(|f| ((*f).to_owned(), json!(0)))
            .collect(),
    )
}

/// Which runtime of `v1/server_settings/<runtime>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runtime {
    Python,
    R,
    Quarto,
}

/// `GET /v1/server_settings/python`, `/r` and `/quarto`, from the
/// operator's interpreters and tools (`GET /interpreters`).
pub async fn runtime(caller: &Caller<'_>, runtime: Runtime) -> Result<Value, ConnectError> {
    let body = caller.get(LIST.path).await?;
    let listed: Interpreters = serde_json::from_value(body).map_err(|_| {
        ConnectError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            crate::error::CODE_OTHER,
            "hub.error: The Hub's list of interpreters could not be read.",
        )
    })?;
    let versions: Vec<String> = match runtime {
        Runtime::Python => listed.python.into_iter().map(|i| i.version).collect(),
        Runtime::R => listed.r.into_iter().map(|i| i.version).collect(),
        Runtime::Quarto => listed
            .tools
            .into_iter()
            .filter(|t| t.name == "quarto")
            .map(|t| t.version)
            .collect(),
    };
    let usable = !versions.is_empty();
    let installations: Vec<Value> = versions
        .into_iter()
        .map(|v| json!({"version": v, "cluster_name": "Local", "image_name": "Local"}))
        .collect();
    let mut out = json!({
        "installations": installations,
        "status": {"enabled": true, "licensed": true, "available": usable, "usable": usable},
    });
    if runtime == Runtime::Python {
        out["api_enabled"] = json!(true);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixed_answers_have_what_the_clients_read() {
        let info = ServerInfo {
            hub_version: "1.2.3".into(),
            public_spaces: false,
            hub_origin: "https://hub.example.org".into(),
            uploads_per_user: 2,
        };
        let s = server_settings(&info);
        assert_eq!(s["version"], "2025.05.0");
        assert_eq!(s["license"]["allow-apis"], true);
        assert_eq!(s["about"], "True Open Seat Hub 1.2.3, Connect extension");
        assert_eq!(
            applications(&info)["access_types"],
            json!(["acl", "logged_in"])
        );
        let public = ServerInfo {
            public_spaces: true,
            ..info
        };
        assert_eq!(
            applications(&public)["access_types"],
            json!(["acl", "logged_in", "all"])
        );
        let sched = scheduler();
        assert_eq!(sched.as_object().unwrap().len(), 22);
        assert!(sched.as_object().unwrap().values().all(|v| v == 0));
    }
}
