//! The `podman` kind's trees and file work (piece 4.3-M, C89, C90, C94,
//! C104, C116): maintenance containers on a fake runtime that records each
//! create body, the operation directories and their archives on a real
//! file system, and the check of the set-up's trees.
//!
//! The fake runtime listens on a Unix socket in a temporary directory and
//! is reached through the real connector, as in `podman_api.rs`. Nothing
//! here needs Podman, root or another user.

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openseat_exec::connect::Owner;
use openseat_exec::podman::api::{self, Client};
use openseat_exec::podman::maint::{
    Maint, MaintError, MaintImage, MaintLimits, OP_LABEL, Tree, claims, describe_end,
};
use openseat_exec::podman::spec::{
    self, Category, DATA_ROOT, ImageEnv, MAINT_CAPABILITIES, RUN_ROOT, SHIM_PATH,
};
use openseat_exec::podman::transfer::{
    self, ARCHIVE, OP_MODE, OP_PREFIX, OpDir, Transfer, TransferError,
};
use openseat_exec::podman::trees::{self, Ids};
use openseat_shim::Limits;
use openseat_shim::exit::ExitRecord;
use openseat_types::id::SpaceId;
use openseat_types::podman::Trees;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const IMAGE: &str = "e3cc35665ff89db570c6c2a9bf58c672cf016faf77aead5acdbd0e07d23a6b93";
const HUB: &str = "test-hub";
const LIMIT: Duration = Duration::from_secs(5);
const LIMITS: Limits = Limits {
    max_bytes: 1 << 20,
    max_entries: 100,
    max_depth: 16,
};

// ---------------------------------------------------------------------
// The fake runtime

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    body: Vec<u8>,
}

impl Seen {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }
}

/// How the fake answers.
#[derive(Clone, Debug)]
struct Script {
    /// The exit code `wait` answers, one per container in turn (the last
    /// one repeated).
    codes: Vec<u16>,
    /// A status `create` answers with instead of making a container.
    create_refused: Option<u16>,
    /// The containers `list` answers.
    listed: Vec<Value>,
    /// Whether `delete` fails.
    delete_fails: bool,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            codes: vec![0],
            create_refused: None,
            listed: Vec::new(),
            delete_fails: false,
        }
    }
}

struct Fake {
    _root: tempfile::TempDir,
    dir: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut tokio::net::UnixStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let mut length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Seen {
        method,
        target,
        body,
    })
}

async fn answer(stream: &mut tokio::net::UnixStream, status: u16, body: Vec<u8>) {
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.shutdown().await;
}

/// The id of the n-th container the fake makes.
fn container_id(n: usize) -> String {
    format!("{n:064x}")
}

impl Fake {
    fn start(script: Script) -> Fake {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_owned();
        let listener = UnixListener::bind(dir.join("podman.sock")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let made = Arc::new(Mutex::new(0usize));
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let log = log.clone();
                let script = script.clone();
                let made = made.clone();
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    log.lock().unwrap().push(request.clone());
                    let path = request
                        .path()
                        .strip_prefix(api::PREFIX)
                        .unwrap_or_default()
                        .to_owned();
                    let (status, body) = if path == "/containers/create" {
                        match script.create_refused {
                            Some(status) => {
                                (status, br#"{"message":"refused by the fake"}"#.to_vec())
                            }
                            None => {
                                let mut n = made.lock().unwrap();
                                *n += 1;
                                let body = json!({"Id": container_id(*n), "Warnings": []});
                                (201, serde_json::to_vec(&body).unwrap())
                            }
                        }
                    } else if path.ends_with("/start") {
                        (204, Vec::new())
                    } else if path.ends_with("/wait") {
                        let n = *made.lock().unwrap();
                        let code = script
                            .codes
                            .get(n.saturating_sub(1))
                            .or(script.codes.last())
                            .copied()
                            .unwrap_or(0);
                        (200, code.to_string().into_bytes())
                    } else if path == "/containers/json" {
                        (200, serde_json::to_vec(&script.listed).unwrap())
                    } else if request.method == "DELETE" {
                        if script.delete_fails {
                            (500, br#"{"message":"cannot delete"}"#.to_vec())
                        } else {
                            // By id, that id; by name, some id.
                            let id = path.strip_prefix("/containers/").unwrap_or_default();
                            let id = if id.len() == 64 {
                                id.to_owned()
                            } else {
                                container_id(999)
                            };
                            (200, serde_json::to_vec(&json!([{"Id": id}])).unwrap())
                        }
                    } else {
                        (599, Vec::new())
                    };
                    answer(&mut stream, status, body).await;
                });
            }
        });
        Fake {
            _root: root,
            dir,
            seen,
            task,
        }
    }

    fn client(&self) -> Client {
        Client::new(
            api::socket_connector(self.dir.clone(), "podman.sock".into(), Owner::Own),
            LIMIT,
        )
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The bodies of every create, in order.
    fn creates(&self) -> Vec<Value> {
        self.seen()
            .iter()
            .filter(|s| s.path().ends_with("/containers/create"))
            .map(|s| serde_json::from_slice(&s.body).unwrap())
            .collect()
    }

    /// What was asked, as `METHOD /path` without the prefix and the ids.
    fn calls(&self) -> Vec<String> {
        self.seen()
            .iter()
            .map(|s| {
                let path = s.path().strip_prefix(api::PREFIX).unwrap_or_default();
                let path = path
                    .split('/')
                    .map(|part| if part.len() == 64 { "{id}" } else { part })
                    .collect::<Vec<_>>()
                    .join("/");
                format!("{} {path}", s.method)
            })
            .collect()
    }
}

// ---------------------------------------------------------------------
// The trees under a temporary directory

struct Layout {
    _root: tempfile::TempDir,
    trees: Trees,
}

/// The set-up's directories of the data tree under a temporary root, with
/// `transfer` 3730 and of the test's own user and group.
fn layout() -> Layout {
    let root = tempfile::tempdir().unwrap();
    let trees = Trees::at(
        &root.path().join("data-root"),
        &root.path().join("run-root"),
    );
    for dir in [
        &trees.data,
        &trees.transfer,
        &trees.logs,
        &trees.run_i,
        &trees.run_h,
        &trees.run_b,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::set_permissions(&trees.transfer, PermissionsExt::from_mode(0o3730)).unwrap();
    Layout { _root: root, trees }
}

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn op_dirs(trees: &Trees) -> Vec<String> {
    std::fs::read_dir(&trees.transfer)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(OP_PREFIX))
        .collect()
}

fn maint(fake: &Fake, layout: &Layout) -> Maint {
    Maint::new(
        fake.client(),
        MaintImage {
            id: IMAGE.into(),
            env: ImageEnv {
                path: "/usr/sbin:/usr/bin:/sbin:/bin".into(),
                lang: Some("C.UTF-8".into()),
            },
        },
        HUB.into(),
        MaintLimits::default(),
        Transfer::open(&layout.trees, me()).unwrap(),
    )
}

fn space() -> SpaceId {
    "7c9e6679-7425-40de-944b-e07fc1f90ae7".parse().unwrap()
}

// ---------------------------------------------------------------------
// The create body of each maintenance operation

fn bind(path: &str, writable: bool) -> Value {
    json!({
        "destination": path,
        "type": "bind",
        "source": path,
        "options": [if writable { "rw" } else { "ro" }, "nosuid", "nodev"],
    })
}

fn mask(root: &str) -> Value {
    json!({
        "destination": root,
        "type": "tmpfs",
        "source": "tmpfs",
        "options": ["ro", "nosuid", "nodev", "noexec", "notmpcopyup", "mode=0755", "size=65536"],
    })
}

/// Every maintenance body: the four capabilities and no other, no network,
/// as id 0, working in `/`, the shim as entrypoint in its `maint` mode,
/// and its mounts exactly `binds` between the shim and the roots' masks
/// before and `/tmp` after.
fn assert_maint_body(body: &Value, binds: &[Value], command: &[&str]) {
    assert_eq!(body["cap_drop"], json!(["ALL"]));
    assert_eq!(body["cap_add"], json!(MAINT_CAPABILITIES));
    assert_eq!(body["privileged"], json!(false));
    assert_eq!(body["no_new_privileges"], json!(true));
    assert_eq!(body["netns"], json!({"nsmode": "none"}));
    assert_eq!(body["network_options"], json!({}));
    assert_eq!(body["dns_server"], json!([]));
    assert_eq!(body["user"], json!("0:0"));
    assert_eq!(body["work_dir"], json!("/"));
    assert_eq!(body["image"], json!(IMAGE));
    assert_eq!(body["entrypoint"], json!([SHIM_PATH]));
    assert_eq!(body["command"], json!(command));
    assert_eq!(body["labels"]["openseat.role"], json!("maint"));
    assert_eq!(body["labels"]["openseat.hub"], json!(HUB));
    assert_eq!(body["labels"][OP_LABEL], json!(command[1]));
    let mut mounts = vec![bind(SHIM_PATH, false), mask(DATA_ROOT), mask(RUN_ROOT)];
    mounts.extend_from_slice(binds);
    mounts.push(json!({
        "destination": "/tmp",
        "type": "tmpfs",
        "source": "tmpfs",
        "options": ["rw", "nosuid", "nodev", format!("size={}", MaintLimits::default().tmp_bytes)],
    }));
    assert_eq!(body["mounts"], json!(mounts), "{command:?}");
    // One tree and at most one operation directory.
    let transfers = binds
        .iter()
        .filter(|b| {
            b["source"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{DATA_ROOT}/transfer/"))
        })
        .count();
    assert_eq!(binds.len() - transfers, 1);
    assert!(transfers <= 1);
    assert!(
        body["name"]
            .as_str()
            .unwrap()
            .starts_with("openseat-maint-")
    );
}

fn data(rest: &str) -> String {
    format!("{DATA_ROOT}/data/{rest}")
}

#[tokio::test]
async fn prepare_categories_mounts_data_and_makes_the_four() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    trees::prepare_categories(&m).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 4);
    for (body, name) in bodies.iter().zip(["spaces", "bundles", "envs", "runs"]) {
        assert_maint_body(
            body,
            &[bind(&format!("{DATA_ROOT}/data"), true)],
            &["maint", "mkdir", &data(name), "0", "0", "0700"],
        );
    }
    // Each container made, started, waited for and deleted, in turn.
    let calls = fake.calls();
    assert_eq!(calls.len(), 16);
    for four in calls.chunks(4) {
        assert_eq!(
            four,
            [
                "POST /containers/create",
                "POST /containers/{id}/start",
                "POST /containers/{id}/wait",
                "DELETE /containers/{id}",
            ]
        );
    }
}

#[tokio::test]
async fn prepare_space_mounts_the_category_only() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let made = trees::prepare_space(&m, space(), 10001).await.unwrap();
    assert_eq!(made, PathBuf::from(data(&format!("spaces/{}", space()))));
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 1);
    assert_maint_body(
        &bodies[0],
        &[bind(&data("spaces"), true)],
        &[
            "maint",
            "mkdir",
            &data(&format!("spaces/{}", space())),
            "10001",
            "10001",
            "0700",
        ],
    );
    assert!(op_dirs(&layout.trees).is_empty());
}

#[tokio::test]
async fn prepare_space_takes_a_directory_that_is_there() {
    // `mkdir` refuses (1); `empty` says it is there and not empty (1).
    let fake = Fake::start(Script {
        codes: vec![1, 1],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    trees::prepare_space(&m, space(), 10001).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 2);
    assert_maint_body(
        &bodies[1],
        &[bind(&data("spaces"), false)],
        &["maint", "empty", &data(&format!("spaces/{}", space()))],
    );
    // Neither made nor there (2): a failure naming the operation.
    let fake = Fake::start(Script {
        codes: vec![1, 2],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::prepare_space(&m, space(), 10001).await.unwrap_err();
    assert!(
        matches!(err, MaintError::Failed { op: "mkdir", .. }),
        "{err}"
    );
    assert!(err.to_string().contains("shim maint mkdir"), "{err}");
    // The id 0 is never a space's.
    assert!(matches!(
        trees::prepare_space(&m, space(), 0).await,
        Err(MaintError::Plan(_))
    ));
}

#[tokio::test]
async fn a_spaces_bundles_and_a_runs_directory_are_the_runtime_users() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let made = trees::prepare_bundles(&m, space()).await.unwrap();
    assert_eq!(made, PathBuf::from(data(&format!("bundles/{}", space()))));
    let run = "4d2c0b1a-0000-4000-8000-000000000001";
    let made = trees::prepare_run(&m, run, 10001).await.unwrap();
    assert_eq!(made, PathBuf::from(data(&format!("runs/{run}"))));
    trees::remove_run(&m, run, LIMIT).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 5);
    assert_maint_body(
        &bodies[0],
        &[bind(&data("bundles"), true)],
        &[
            "maint",
            "mkdir",
            &data(&format!("bundles/{}", space())),
            "0",
            "0",
            "0700",
        ],
    );
    assert_maint_body(
        &bodies[1],
        &[bind(&data("runs"), true)],
        &[
            "maint",
            "mkdir",
            &data(&format!("runs/{run}")),
            "0",
            "0",
            "0700",
        ],
    );
    for (body, name) in bodies[2..4].iter().zip(["work", "output"]) {
        assert_maint_body(
            body,
            &[bind(&data(&format!("runs/{run}")), true)],
            &[
                "maint",
                "mkdir",
                &data(&format!("runs/{run}/{name}")),
                "10001",
                "10001",
                "0700",
            ],
        );
    }
    assert_maint_body(
        &bodies[4],
        &[bind(&data("runs"), true)],
        &["maint", "remove", &data("runs"), run],
    );
    assert!(matches!(
        trees::prepare_run(&m, "../x", 10001).await,
        Err(MaintError::Plan(_))
    ));
}

#[tokio::test]
async fn remove_space_removes_both_trees_by_their_categories() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    trees::remove_space(&m, space(), LIMIT).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 2);
    let name = space().to_string();
    assert_maint_body(
        &bodies[0],
        &[bind(&data("spaces"), true)],
        &["maint", "remove", &data("spaces"), &name],
    );
    assert_maint_body(
        &bodies[1],
        &[bind(&data("bundles"), true)],
        &["maint", "remove", &data("bundles"), &name],
    );
}

#[tokio::test]
async fn remove_space_fails_while_a_tree_is_left() {
    // The second removal is refused: not `Ok`, so the caller keeps the
    // space's container id (C104).
    let fake = Fake::start(Script {
        codes: vec![0, 1],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), LIMIT).await.unwrap_err();
    assert!(
        matches!(&err, MaintError::Failed { op: "remove", status: 1, tree } if tree == Path::new(&data("bundles"))),
        "{err}"
    );
}

#[tokio::test]
async fn empty_run_dir_mounts_that_directory_alone() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let id = "3f2b8c1e-5d4a-4c6b-9e7f-1a2b3c4d5e6f";
    trees::empty_run_dir(&m, id).await.unwrap();
    let dir = format!("{RUN_ROOT}/i/{id}");
    assert_maint_body(
        &fake.creates()[0],
        &[bind(&dir, true)],
        &["maint", "clear", &dir],
    );
    for bad in ["..", "a/b", ".hidden", ""] {
        assert!(matches!(
            trees::empty_run_dir(&m, bad).await,
            Err(MaintError::Plan(_))
        ));
    }
    assert_eq!(fake.creates().len(), 1, "nothing sent for a bad id");
}

#[tokio::test]
async fn crossing_in_and_out_mount_one_tree_and_one_operation_directory() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir_all(from.join("sub")).unwrap();
    std::fs::write(from.join("sub/app.py"), b"print(1)").unwrap();
    let bundle = Tree::Bundle(space(), "b1".into());
    // In: the Hub's archive, unpacked by maintenance; the fake does not
    // unpack, but the archive was there for it to read.
    let summary = m
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap();
    assert_eq!((summary.files, summary.directories), (1, 1));
    let bodies = fake.creates();
    let op = bodies[0]["command"][2].as_str().unwrap().to_owned();
    let op_dir = op.strip_suffix(&format!("/{ARCHIVE}")).unwrap().to_owned();
    assert!(
        op_dir.starts_with(&format!("{DATA_ROOT}/transfer/{OP_PREFIX}")),
        "{op_dir}"
    );
    let limits = [
        "--max-bytes",
        "1048576",
        "--max-entries",
        "100",
        "--max-depth",
        "16",
    ];
    let tree = data(&format!("bundles/{}/b1", space()));
    let mut command = vec!["maint", "unpack", &op, &tree, "0", "0"];
    command.extend(limits);
    assert_maint_body(
        &bodies[0],
        &[bind(&tree, true), bind(&op_dir, false)],
        &command,
    );
    assert!(op_dirs(&layout.trees).is_empty(), "removed after");

    // Out: maintenance packs into a directory of its own; the fake wrote
    // nothing, so the Hub finds no archive, and the directory is removed.
    let into = hub.path().join("output");
    std::fs::create_dir(&into).unwrap();
    let output = Tree::RunTree("r1".into(), true);
    let err = m
        .cross_out(&output, &into, LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(matches!(err, MaintError::Transfer(_)), "{err}");
    let bodies = fake.creates();
    let op = bodies[1]["command"][3].as_str().unwrap().to_owned();
    let op_dir = op.strip_suffix(&format!("/{ARCHIVE}")).unwrap().to_owned();
    let tree = data("runs/r1/output");
    let mut command = vec!["maint", "pack", &tree, &op];
    command.extend(limits);
    assert_maint_body(
        &bodies[1],
        &[bind(&tree, false), bind(&op_dir, true)],
        &command,
    );
    assert!(op_dirs(&layout.trees).is_empty(), "removed after");
}

#[tokio::test]
async fn an_operation_directory_is_removed_after_a_failed_operation() {
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    let bundle = Tree::Bundle(space(), "b1".into());
    // Refused by the shim (status 1).
    let layout = layout();
    let fake = Fake::start(Script {
        codes: vec![1],
        ..Script::default()
    });
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MaintError::Failed { op: "unpack", .. }),
        "{err}"
    );
    assert!(op_dirs(&layout.trees).is_empty());
    // Refused by the runtime before any container was made.
    let fake = Fake::start(Script {
        create_refused: Some(500),
        ..Script::default()
    });
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(matches!(err, MaintError::Api(_)), "{err}");
    assert!(op_dirs(&layout.trees).is_empty());
    // A container that cannot be deleted: left over, and said so.
    let fake = Fake::start(Script {
        codes: vec![1],
        delete_fails: true,
        ..Script::default()
    });
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::LeftOver { status: Some(1), name, .. } if name.starts_with("openseat-maint-")),
        "{err}"
    );
    assert!(op_dirs(&layout.trees).is_empty());
    // A tree the archive refuses: nothing is sent.
    std::os::unix::fs::symlink("/etc", from.join("l")).unwrap();
    let fifo = from.join("p");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o600),
        0,
    )
    .unwrap();
    let fake = Fake::start(Script::default());
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Transfer(TransferError::Refused(r)) if r.entry == "p"),
        "{err}"
    );
    assert!(fake.creates().is_empty());
    assert!(op_dirs(&layout.trees).is_empty());
}

#[tokio::test]
async fn at_start_left_over_containers_and_operation_directories_are_removed() {
    let mine = |n: usize, role: &str| {
        json!({
            "Id": container_id(n),
            "Names": [format!("openseat-{role}-{n}")],
            "Labels": {"openseat.hub": HUB, "openseat.role": role},
            "State": "exited",
        })
    };
    let fake = Fake::start(Script {
        listed: vec![mine(1, "maint"), mine(2, "instance"), mine(3, "maint")],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    // A stopped Hub left an operation directory with its archive.
    let left = OpDir::make(m.transfer()).unwrap();
    std::fs::write(left.host_path().join(ARCHIVE), b"left").unwrap();
    let left_name = left.name().to_owned();
    std::mem::forget(left);
    // The runtime user planted an entry; it is not the Hub's.
    std::fs::write(layout.trees.transfer.join("planted"), b"").unwrap();
    let started = trees::start(&m).await.unwrap();
    assert_eq!(
        started.containers.removed,
        ["openseat-maint-1", "openseat-maint-3"]
    );
    assert!(started.containers.kept.is_empty());
    assert_eq!(started.op_dirs.removed, [left_name]);
    assert_eq!(started.op_dirs.foreign, ["planted"]);
    assert!(op_dirs(&layout.trees).is_empty());
    // The instance was not touched; the categories were then made.
    let calls = fake.calls();
    assert_eq!(calls[0], "GET /containers/json");
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("DELETE")).count(),
        2 + 4
    );
    assert_eq!(fake.creates().len(), 4);
}

// ---------------------------------------------------------------------
// Operation directories and archives on the Hub's side

#[test]
fn an_operation_directory_is_the_hubs_random_and_0770() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let a = OpDir::make(&transfer).unwrap();
    let b = OpDir::make(&transfer).unwrap();
    assert_ne!(a.name(), b.name());
    let rest = a.name().strip_prefix(OP_PREFIX).unwrap();
    assert_eq!(rest.len(), 32);
    let meta = std::fs::symlink_metadata(a.host_path()).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.mode() & 0o7777, OP_MODE);
    assert_eq!(meta.uid(), me());
    assert_eq!(
        meta.gid(),
        std::fs::metadata(&layout.trees.transfer).unwrap().gid()
    );
    assert_eq!(
        a.path(),
        PathBuf::from(format!("{DATA_ROOT}/transfer/{}", a.name()))
    );
    // Removed with what it holds, by `remove` or when dropped.
    std::fs::create_dir(a.host_path().join("d")).unwrap();
    std::fs::write(a.host_path().join("d/f"), b"x").unwrap();
    let a_path = a.host_path();
    a.remove().unwrap();
    assert!(!a_path.exists());
    let b_path = b.host_path();
    drop(b);
    assert!(!b_path.exists());
}

#[test]
fn transfer_is_refused_unless_it_is_the_set_ups() {
    let layout = layout();
    // Not sticky.
    std::fs::set_permissions(&layout.trees.transfer, PermissionsExt::from_mode(0o2730)).unwrap();
    let err = Transfer::open(&layout.trees, me()).unwrap_err();
    assert!(err.to_string().contains("sticky"), "{err}");
    // A link in its place.
    let real = layout.trees.transfer.with_file_name("real");
    std::fs::rename(&layout.trees.transfer, &real).unwrap();
    std::fs::set_permissions(&real, PermissionsExt::from_mode(0o3730)).unwrap();
    std::os::unix::fs::symlink(&real, &layout.trees.transfer).unwrap();
    assert!(Transfer::open(&layout.trees, me()).is_err());
    // A link on the way.
    let other = layout
        .trees
        .data
        .parent()
        .unwrap()
        .with_file_name("other-root");
    std::os::unix::fs::symlink(layout.trees.data.parent().unwrap(), &other).unwrap();
    std::fs::remove_file(&layout.trees.transfer).unwrap();
    std::fs::rename(&real, &layout.trees.transfer).unwrap();
    let through = Trees::at(&other, layout.trees.run_i.parent().unwrap());
    assert!(Transfer::open(&layout.trees, me()).is_ok());
    assert!(Transfer::open(&through, me()).is_err());
}

#[test]
fn an_archive_crosses_both_ways_by_the_rules() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let tree = hub.path().join("tree");
    std::fs::create_dir_all(tree.join("a/b")).unwrap();
    std::fs::write(tree.join("a/b/f"), b"content").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", tree.join("a/l")).unwrap();
    let op = OpDir::make(&transfer).unwrap();
    let sent = transfer::from_hub(&op, &tree, LIMITS).unwrap();
    let archive = op.host_path().join(ARCHIVE);
    assert_eq!(
        std::fs::metadata(&archive).unwrap().mode() & 0o7777,
        transfer::ARCHIVE_MODE
    );
    let into = hub.path().join("into");
    std::fs::create_dir(&into).unwrap();
    let got = transfer::to_hub(&op, &into, LIMITS).unwrap();
    assert_eq!(sent, got);
    assert_eq!(std::fs::read(into.join("a/b/f")).unwrap(), b"content");
    assert_eq!(
        std::fs::read_link(into.join("a/l")).unwrap(),
        Path::new("/etc/passwd")
    );
    assert!(!archive.exists(), "the Hub removed the archive");
    op.remove().unwrap();
}

/// One ustar header of the archive's subset, and its content.
fn entry(name: &str, kind: u8, mode: u32, content: &[u8], link: &str) -> Vec<u8> {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |field: &mut [u8], value: u64| {
        let digits = format!("{value:0width$o}", width = field.len() - 1);
        field[..digits.len()].copy_from_slice(digits.as_bytes());
    };
    octal(&mut h[100..108], u64::from(mode));
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], content.len() as u64);
    octal(&mut h[136..148], 0);
    h[156] = kind;
    h[157..157 + link.len()].copy_from_slice(link.as_bytes());
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
    let digits = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(digits.as_bytes());
    let mut out = h.to_vec();
    out.extend_from_slice(content);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

fn archive_of(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut out = entries.concat();
    out.extend_from_slice(&[0u8; 1024]);
    out
}

/// Writes `bytes` as the archive maintenance would have written.
fn planted(op: &OpDir, bytes: &[u8]) {
    std::fs::write(op.host_path().join(ARCHIVE), bytes).unwrap();
}

#[test]
fn the_hubs_side_refuses_a_hostile_archive_naming_the_entry() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let outside = hub.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), b"kept").unwrap();
    let cases: Vec<(&str, Vec<u8>, &str, &str)> = vec![
        (
            "a link leading out, then an entry beneath it",
            archive_of(&[
                entry("out", b'2', 0o777, b"", outside.to_str().unwrap()),
                entry("out/kept", b'0', 0o644, b"replaced", ""),
            ]),
            "out/kept",
            "beneath a link",
        ),
        (
            "a fifo",
            archive_of(&[entry("p", b'6', 0o644, b"", "")]),
            "p",
            "pipe",
        ),
        (
            "a hard link",
            archive_of(&[
                entry("f", b'0', 0o644, b"x", ""),
                entry("h", b'1', 0o644, b"", "f"),
            ]),
            "h",
            "hard link",
        ),
        (
            "a device",
            archive_of(&[entry("dev", b'3', 0o644, b"", "")]),
            "dev",
            "device",
        ),
        (
            "a set-user-id file",
            archive_of(&[entry("su", b'0', 0o4755, b"x", "")]),
            "su",
            "set-user-id",
        ),
        (
            "a name leading out",
            archive_of(&[entry("../escape", b'0', 0o644, b"x", "")]),
            "../escape",
            "`..`",
        ),
    ];
    for (what, bytes, named, reason) in cases {
        let op = OpDir::make(&transfer).unwrap();
        planted(&op, &bytes);
        let into = hub.path().join("into");
        std::fs::create_dir(&into).unwrap();
        let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
        match &err {
            TransferError::Refused(r) => {
                assert_eq!(r.entry, named, "{what}: {err}");
                assert!(r.reason.contains(reason), "{what}: {err}");
            }
            other => panic!("{what}: {other}"),
        }
        assert_eq!(std::fs::read_dir(&into).unwrap().count(), 0, "{what}");
        assert!(!op.host_path().join(ARCHIVE).exists(), "{what}");
        op.remove().unwrap();
        std::fs::remove_dir(&into).unwrap();
        assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"kept");
        assert!(!hub.path().join("escape").exists());
    }
}

#[test]
fn the_archive_itself_must_be_one_regular_file_of_bounded_size() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let into = hub.path().join("into");
    std::fs::create_dir(&into).unwrap();
    let good = archive_of(&[entry("f", b'0', 0o644, b"x", "")]);
    let secret = hub.path().join("secret.tar");
    std::fs::write(&secret, &good).unwrap();
    // A link to a file elsewhere.
    let op = OpDir::make(&transfer).unwrap();
    std::os::unix::fs::symlink(&secret, op.host_path().join(ARCHIVE)).unwrap();
    assert!(transfer::to_hub(&op, &into, LIMITS).is_err());
    assert!(secret.exists(), "only the name in the directory is removed");
    op.remove().unwrap();
    // A second name of a file.
    let op = OpDir::make(&transfer).unwrap();
    std::fs::hard_link(&secret, op.host_path().join(ARCHIVE)).unwrap();
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("names"), "{err}");
    op.remove().unwrap();
    // A fifo: refused at once, without blocking.
    let op = OpDir::make(&transfer).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        op.host_path().join(ARCHIVE),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o644),
        0,
    )
    .unwrap();
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
    op.remove().unwrap();
    // Larger than its limits allow.
    let op = OpDir::make(&transfer).unwrap();
    planted(
        &op,
        &vec![0u8; (transfer::archive_bound(LIMITS) + 1) as usize],
    );
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("more than"), "{err}");
    op.remove().unwrap();
    // Of another owner than the runtime user.
    let op = OpDir::make(&transfer).unwrap();
    planted(&op, &good);
    let other = Transfer::open(&layout.trees, me() + 1).unwrap();
    let op_other = OpDir::make(&other).unwrap();
    planted(&op_other, &good);
    let err = transfer::to_hub(&op_other, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("not to the runtime user"), "{err}");
    // And the good one is read.
    transfer::to_hub(&op, &into, LIMITS).unwrap();
    assert_eq!(std::fs::read(into.join("f")).unwrap(), b"x");
}

// ---------------------------------------------------------------------
// The exit record as claims

#[test]
fn a_record_is_a_claim_and_anything_refused_is_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let fd = rustix::fs::open(
        dir.path(),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    use std::os::fd::AsFd;
    assert_eq!(claims(fd.as_fd(), "exit", me()), None);
    std::fs::write(
        dir.path().join("exit"),
        "status=3\nsignal=9\noom_kills=2\ndeadline=true\n",
    )
    .unwrap();
    let read = claims(fd.as_fd(), "exit", me()).unwrap();
    assert_eq!(read.status, Some(3));
    // Of another owner: no record.
    assert_eq!(claims(fd.as_fd(), "exit", me() + 1), None);
    // A link: no record.
    std::os::unix::fs::symlink(dir.path().join("exit"), dir.path().join("link")).unwrap();
    assert_eq!(claims(fd.as_fd(), "link", me()), None);
    // The status is always Podman's; a deadline only where the Hub's clock
    // agrees.
    let ended = describe_end(Some(137), Some(read), false);
    assert_eq!(
        ended,
        ExitRecord {
            status: Some(137),
            signal: Some(9),
            oom_kills: 2,
            deadline: false,
            failed: None,
        }
    );
    assert!(describe_end(Some(137), Some(read), true).deadline);
    assert_eq!(describe_end(None, None, true), ExitRecord::default());
}

// ---------------------------------------------------------------------
// The check of the set-up's trees (C106)

#[test]
fn the_trees_are_checked_against_the_set_ups_modes() {
    let root = tempfile::tempdir().unwrap();
    let trees = Trees::at(&root.path().join("d"), &root.path().join("r"));
    let socket_dir = root.path().join("s");
    let (uid, gid) = (me(), rustix::process::getegid().as_raw());
    let ids = Ids {
        hub: (uid, gid),
        runtime: (uid, gid),
    };
    let modes: BTreeMap<PathBuf, u32> = [
        (socket_dir.clone(), 0o750),
        (root.path().join("d"), 0o711),
        (trees.data.clone(), 0o700),
        (trees.transfer.clone(), 0o3730),
        (trees.logs.clone(), 0o710),
        (root.path().join("r"), 0o710),
        (trees.run_i.clone(), 0o710),
        (trees.run_h.clone(), 0o710),
        (trees.run_b.clone(), 0o710),
    ]
    .into_iter()
    .collect();
    for (path, mode) in &modes {
        std::fs::create_dir_all(path).unwrap();
        std::fs::set_permissions(path, PermissionsExt::from_mode(*mode)).unwrap();
    }
    let found = trees::check_paths(&trees, &socket_dir, &ids);
    // The data root is root's: only the test that runs as root has it so.
    let data_root = root.path().join("d");
    if uid == 0 && gid == 0 {
        assert!(found.is_empty(), "{found:?}");
    } else {
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, data_root);
        assert!(found[0].reason.contains("belongs to"), "{}", found[0]);
    }
    let others = |found: Vec<trees::TreeRefusal>| {
        found
            .into_iter()
            .filter(|r| r.path != data_root)
            .collect::<Vec<_>>()
    };
    // Another mode, special bits included.
    std::fs::set_permissions(&trees.transfer, PermissionsExt::from_mode(0o2730)).unwrap();
    let found = others(trees::check_paths(&trees, &socket_dir, &ids));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].path, trees.transfer);
    assert!(found[0].reason.contains("2730, not 3730"), "{}", found[0]);
    std::fs::set_permissions(&trees.transfer, PermissionsExt::from_mode(0o3730)).unwrap();
    // A link in a directory's place.
    let moved = root.path().join("logs-elsewhere");
    std::fs::rename(&trees.logs, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &trees.logs).unwrap();
    let found = others(trees::check_paths(&trees, &socket_dir, &ids));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].reason.contains("not a directory"), "{}", found[0]);
    // Another owner.
    let ids_other = Ids {
        hub: (uid + 1, gid),
        runtime: (uid, gid),
    };
    std::fs::remove_file(&trees.logs).unwrap();
    std::fs::rename(&moved, &trees.logs).unwrap();
    let found = others(trees::check_paths(&trees, &socket_dir, &ids_other));
    // transfer, logs, the run root and its three are the Hub's.
    assert_eq!(found.len(), 6, "{found:?}");
    // Parents: each one that is not root's, or that its group or others
    // may change, is refused; the others pass.
    let parents = trees::check_parents(&trees, &socket_dir);
    let open = |path: &Path| {
        let meta = std::fs::symlink_metadata(path).unwrap();
        meta.uid() != 0 || meta.mode() & 0o022 != 0
    };
    let below = root.path().join("d");
    let expected: Vec<&Path> = below.ancestors().skip(1).filter(|p| open(p)).collect();
    let refused: Vec<&Path> = parents.iter().map(|r| r.path.as_path()).collect();
    assert_eq!(refused, expected, "{parents:?}");
    // `/` and the system's own parents of the default trees pass where
    // they are root's.
    let default = Trees::default();
    let system = trees::check_parents(&default, Path::new("/run/openseat-podman"));
    for refusal in &system {
        assert!(
            refusal.reason.contains("cannot be looked at")
                || std::fs::symlink_metadata(&refusal.path).unwrap().uid() != 0
                || std::fs::symlink_metadata(&refusal.path).unwrap().mode() & 0o022 != 0,
            "{refusal}"
        );
    }
}

#[test]
fn categories_are_mounted_by_maintenance_only() {
    let plan_for = |role| {
        let mut labels = BTreeMap::new();
        labels.insert("openseat.hub".to_owned(), HUB.to_owned());
        spec::ContainerPlan {
            role,
            name: "openseat-x".into(),
            image_id: IMAGE.into(),
            user: if role == spec::Role::Maint {
                (0, 0)
            } else {
                (10001, 10001)
            },
            work_dir: PathBuf::from("/"),
            image_env: ImageEnv {
                path: "/bin".into(),
                lang: None,
            },
            mounts: vec![spec::Mount {
                source: PathBuf::from(data("spaces")),
                target: PathBuf::from(data("spaces")),
                writable: true,
            }],
            tmp_bytes: 1 << 20,
            limits: spec::Limits {
                memory_bytes: 1 << 20,
                cpu_quota: 100_000,
                pids: 4,
            },
            network: spec::Net::None,
            labels,
            shim_args: vec![role.shim_mode().into()],
            stop_timeout: Duration::from_secs(1),
            capabilities: if role == spec::Role::Maint {
                MAINT_CAPABILITIES.to_vec()
            } else {
                Vec::new()
            },
        }
    };
    assert_eq!(spec::check(&plan_for(spec::Role::Maint)), Ok(()));
    for role in [spec::Role::Instance, spec::Role::Run, spec::Role::Build] {
        let err = spec::check(&plan_for(role)).unwrap_err();
        assert_eq!(err.field, "mounts");
        assert!(err.reason.contains("category"), "{err}");
    }
    for category in [Category::Data].into_iter().chain(Category::UNDER_DATA) {
        assert_eq!(spec::category_of(&category.path()), Some(category));
        assert_eq!(spec::place_of(&category.path()), None);
    }
    assert_eq!(spec::category_of(DATA_ROOT), None);
    assert_eq!(spec::category_of(&data("other")), None);
    assert_eq!(spec::category_of(&data("spaces/s")), None);
    // A category and an entry of it are one inside the other.
    let mut nested = plan_for(spec::Role::Maint);
    nested.mounts.push(spec::Mount {
        source: PathBuf::from(data("spaces/s")),
        target: PathBuf::from(data("spaces/s")),
        writable: true,
    });
    assert_eq!(spec::check(&nested).unwrap_err().field, "mounts");
    // Only maintenance has the roots masked.
    assert!(spec::masks_roots(spec::Role::Maint));
    for role in spec::Role::ALL {
        if role != spec::Role::Maint {
            assert!(!spec::masks_roots(role));
        }
    }
}
