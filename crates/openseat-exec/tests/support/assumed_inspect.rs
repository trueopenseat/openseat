//! An inspect answer as Podman 4.9.3 is **assumed** to give it for a create
//! body that was not recorded (C120(1)): the recorded answer of the
//! instance (`inspect.json`), with every field that follows from the body
//! written as the recording shows Podman writing it for the instance's
//! body. The test `the_assumed_answer_of_the_instance_is_the_recorded_one`
//! (in `podman_api.rs`) shows that these rules give back the recorded
//! answer from the instance's body.
//!
//! The roots' masks (C116(1)) are written as `HostConfig.Tmpfs` shows
//! `/tmp`, with the body's options in order but `notmpcopyup`, then
//! `rprivate` (and no `tmpcopyup`), and not in `Mounts`; `HOME` is the
//! body's (where a body names none, `/root` for the id 0 and the working
//! directory otherwise, as recorded). The recorded maintenance container
//! (`inspect-maint-initialized.json`) is compared by `podman_api.rs`
//! itself; this answer stands in for the bodies that were not recorded
//! (`podman_maint.rs` builds it on `inspect-initialized.json`, the state in
//! which the kind compares).

use serde_json::{Value, json};

/// The answer for `body`, made by Podman as the container `id`, from the
/// recorded answer `recorded`.
pub fn assumed_inspect(recorded: &Value, body: &Value, id: &str) -> Value {
    let mut answer = recorded.clone();
    answer["Id"] = json!(id);
    answer["Name"] = body["name"].clone();
    answer["Image"] = body["image"].clone();
    answer["Path"] = body["entrypoint"][0].clone();
    answer["Args"] = body["command"].clone();
    let added: Vec<String> = body["cap_add"]
        .as_array()
        .map(|caps| {
            caps.iter()
                .map(|c| format!("CAP_{}", c.as_str().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    // Podman 4.9 writes no capability as `null`.
    let caps = if added.is_empty() {
        Value::Null
    } else {
        json!(added)
    };
    answer["BoundingCaps"] = caps.clone();
    answer["EffectiveCaps"] = caps;

    let config = &mut answer["Config"];
    config["Cmd"] = body["command"].clone();
    config["User"] = body["user"].clone();
    config["Umask"] = body["umask"].clone();
    config["WorkingDir"] = body["work_dir"].clone();
    config["Labels"] = body["labels"].clone();
    config["StopTimeout"] = body["stop_timeout"].clone();
    // The host name is the short id (recorded).
    let hostname = json!(id.get(..12).unwrap_or(id));
    config["Hostname"] = hostname.clone();
    let mut env: Vec<Value> = Vec::new();
    if let Some(vars) = body["env"].as_object() {
        for name in ["PATH", "LANG"] {
            if let Some(value) = vars.get(name).and_then(Value::as_str) {
                env.push(json!(format!("{name}={value}")));
            }
        }
    }
    // HOME: the body's own (C127(6): every body of the Hub's names it,
    // and a value the body gives is kept, assumed until the recorder's two
    // cases show it). A body without one (the recorded bodies) gets what
    // the recording shows: `/root` for the id 0, which the image's user
    // database names; the working directory where the image does not
    // know the user.
    let home = match body["env"]["HOME"].as_str() {
        Some(home) => home,
        None if body["user"].as_str().is_some_and(|u| u.starts_with("0:")) => "/root",
        None => body["work_dir"].as_str().unwrap_or("/"),
    };
    env.push(json!(format!("HOME={home}")));
    env.push(json!(format!(
        "HOSTNAME={}",
        hostname.as_str().unwrap_or_default()
    )));
    config["Env"] = json!(env);

    let host = &mut answer["HostConfig"];
    let limits = &body["resource_limits"];
    host["Memory"] = limits["memory"]["limit"].clone();
    host["MemorySwap"] = limits["memory"]["swap"].clone();
    host["CpuQuota"] = limits["cpu"]["quota"].clone();
    host["CpuPeriod"] = limits["cpu"]["period"].clone();
    host["PidsLimit"] = limits["pids"]["limit"].clone();
    host["NetworkMode"] = body["netns"]["nsmode"].clone();
    host["Dns"] = body["dns_server"].clone();
    host["CapAdd"] = json!(added);
    // Podman 4.9 writes the groups of the body as it stored them; no body
    // with groups was recorded (assumed).
    host["GroupAdd"] = match &body["groups"] {
        Value::Null => json!([]),
        groups => groups.clone(),
    };
    if let Some(dropped) = host["CapDrop"].as_array_mut() {
        dropped.retain(|c| !added.iter().any(|a| Some(a.as_str()) == c.as_str()));
    }

    let mut tmpfs = serde_json::Map::new();
    let mut binds = Vec::new();
    let mut mounts = Vec::new();
    for mount in body["mounts"].as_array().into_iter().flatten() {
        let options: Vec<&str> = mount["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let destination = mount["destination"].as_str().unwrap_or_default();
        match mount["type"].as_str() {
            Some("tmpfs") => {
                let mut shown: Vec<&str> = options
                    .iter()
                    .copied()
                    .filter(|o| *o != "notmpcopyup")
                    .collect();
                shown.push("rprivate");
                if !options.contains(&"notmpcopyup") {
                    shown.push("tmpcopyup");
                }
                tmpfs.insert(destination.to_owned(), json!(shown.join(",")));
            }
            _ => {
                let source = mount["source"].as_str().unwrap_or_default();
                let mut kept: Vec<&str> = options.clone();
                kept.extend(["rprivate", "rbind"]);
                binds.push(json!(format!("{source}:{destination}:{}", kept.join(","))));
                mounts.push(json!({
                    "Type": "bind",
                    "Source": source,
                    "Destination": destination,
                    "Driver": "",
                    "Mode": "",
                    "Options": ["nosuid", "nodev", "rbind"],
                    "RW": options.contains(&"rw"),
                    "Propagation": "rprivate",
                }));
            }
        }
    }
    host["Tmpfs"] = Value::Object(tmpfs);
    host["Binds"] = json!(binds);
    answer["Mounts"] = json!(mounts);
    answer
}
