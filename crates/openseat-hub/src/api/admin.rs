//! `GET /admin/status`: what an operator checks first.

use super::meta::meta_of;
use super::{ApiResult, Caller, ok};
use crate::state::{App, has_protection};
use axum::extract::State;
use axum::response::Response;
use openseat_exec::env::Platform;
use openseat_exec::{Capabilities, Established};
use openseat_store::sqlite::SqliteStore;
use openseat_types::api::Timestamp;
use openseat_types::api::admin::{
    AdminStatus, BackendStatus, DatabaseStatus, HostBudget, NodeStatus, ProtectionStatus,
    VersionsStatus,
};
use openseat_types::api::backends::{BackendInfo, BackendState, ProtectionInfo, ProtectionLevel};
use openseat_types::config::Protection;
use openseat_types::plan::PLAN_VERSION;
use openseat_types::units::ByteSize;
use std::path::Path;
use std::sync::Arc;

/// The first line a tool prints for `--version`, without the tool's name.
pub async fn tool_version(tool: &Path) -> Option<String> {
    let output = tokio::process::Command::new(tool)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let version = line.split_whitespace().nth(1).unwrap_or(line);
    (!version.is_empty()).then(|| version.to_owned())
}

pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

pub fn platform_text() -> String {
    let platform = Platform::detect();
    format!("{} {} {}", platform.os, platform.os_version, platform.arch)
}

pub async fn status_of(app: &App) -> AdminStatus {
    // The default backend, by its name; the others are shown by
    // `GET /api/v1/admin/backends`.
    let default = app.backends.default_name().to_owned();
    let entry = openseat_exec::kinds::entries(&app.config)
        .into_iter()
        .find(|entry| entry.name == default)
        .cloned()
        .unwrap_or_else(|| app.config.default_backend().clone());
    let caps = app.capabilities(&default).unwrap_or_else(|| {
        Capabilities::uniform(&default, &Established::missing("not configured"))
    });
    let required = app.required_protections(&default);
    let protections: Vec<ProtectionStatus> = Protection::ALL
        .into_iter()
        .map(|name| ProtectionStatus {
            name,
            present: has_protection(&caps, name),
            required: required.contains(&name),
        })
        .collect();
    let ready = protections.iter().all(|p| p.present || !p.required);
    // What the dispatcher runs now, and what it may use at most.
    let mut instances = 0u32;
    let mut memory = 0u64;
    for space in app.dispatcher.spaces() {
        let Some(status) = app.dispatcher.status(space) else {
            continue;
        };
        let live = status
            .instances
            .iter()
            .filter(|i| !i.state.is_terminal())
            .count() as u32;
        instances += live;
        if let Ok(Some(spec)) = app.deployer.wanted_spec(space).await {
            memory += u64::from(live) * spec.settings.memory.as_bytes();
        }
    }
    let meta = meta_of(app);
    AdminStatus {
        node: NodeStatus {
            id: crate::config::NODE_ID.to_owned(),
            host: host_name(),
            platform: platform_text(),
        },
        backend: BackendStatus {
            name: entry.name,
            kind: entry.kind,
            protections,
            ready,
        },
        database: DatabaseStatus {
            kind: "sqlite".to_owned(),
            available: app.store.ping().await,
            schema_version: u32::try_from(SqliteStore::schema_version()).unwrap_or(0),
        },
        versions: VersionsStatus {
            hub: meta.server_version,
            api: meta.api_versions,
            project_schema: meta.project_schema_versions,
            plan: PLAN_VERSION,
            uv: tool_version(&app.config.tools.uv).await,
            renv: (!app.config.interpreters.r.is_empty())
                .then(|| app.config.tools.renv_version.clone()),
        },
        host_budget: HostBudget {
            instances,
            max_instances: app.config.limits.host_instances,
            memory: ByteSize::from_bytes(memory),
            max_memory: app.config.limits.host_memory,
        },
        content_mode: app.config.content.mode,
        warnings: app.warnings(),
        backends: backend_infos(app).await,
    }
}

/// A protection's state as the API shows it.
pub fn level_of(state: &Established) -> ProtectionLevel {
    match state {
        Established::Tested => ProtectionLevel::Tested,
        Established::Derived { from } => ProtectionLevel::Derived { from: from.clone() },
        Established::Partial { limit } => ProtectionLevel::Partial {
            limit: limit.clone(),
        },
        Established::Missing { reason } => ProtectionLevel::Missing {
            reason: reason.clone(),
        },
        Established::Pending { reason } => ProtectionLevel::Pending {
            reason: reason.clone(),
        },
    }
}

/// Every configured backend as `admin status` and `admin backends` show
/// it, the default first: its state, whether it is for testing only and
/// whether it is unprotected (C50), its standing warning, its six
/// protections and when they were last established (C25), and its spaces
/// and instances. What the store cannot say is left at nothing.
pub async fn backend_infos(app: &App) -> Vec<BackendInfo> {
    use openseat_store::repo::BackendRepo;
    let default = app.backends.default_name().to_owned();
    let mut names: Vec<String> = app
        .backends
        .names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    names.sort_by_key(|name| *name != default);
    let counts = app.store.space_counts().await.unwrap_or_default();
    // The instances of this node, by the backend of their space.
    let mut instances: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for space in app.dispatcher.spaces() {
        let Some(status) = app.dispatcher.status(space) else {
            continue;
        };
        let live = status
            .instances
            .iter()
            .filter(|i| !i.state.is_terminal())
            .count() as u32;
        if live == 0 {
            continue;
        }
        if let Ok(Some(name)) = app.store.space_backend(space).await {
            *instances.entry(name).or_default() += live;
        }
    }
    let entries = openseat_exec::kinds::entries(&app.config);
    let mut infos = Vec::new();
    for name in names {
        let Some(caps) = app.capabilities(&name) else {
            continue;
        };
        let entry = entries.iter().find(|entry| entry.name == name);
        let required = app.required_protections(&name);
        let protections = caps
            .protections
            .iter()
            .filter_map(|report| {
                let protection = Protection::ALL
                    .into_iter()
                    .find(|p| p.as_str() == report.protection.as_str())?;
                Some(ProtectionInfo {
                    name: protection,
                    instances: level_of(&report.instances),
                    builds: level_of(&report.builds),
                    required: required.contains(&protection),
                })
            })
            .collect();
        let established_at = app
            .store
            .protections(&name)
            .await
            .ok()
            .flatten()
            .map(|check| Timestamp::from_millis(check.checked_at));
        infos.push(BackendInfo {
            kind: entry.map_or_else(|| caps.kind.clone(), |e| e.kind.as_str().to_owned()),
            state: app
                .backends
                .state_of(&name)
                .await
                .unwrap_or(BackendState::Unknown),
            default: name == default,
            testing_only: caps.testing_only,
            unprotected: caps.unprotected(),
            warning: caps.warning.clone(),
            protections,
            established_at,
            spaces: counts.get(&name).copied().unwrap_or(0),
            instances: instances.get(&name).copied().unwrap_or(0),
            publishers: entry.map(|e| e.publishers.clone()).unwrap_or_default(),
            name,
        });
    }
    infos
}

pub async fn status(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    Ok(ok(&status_of(&app).await))
}
