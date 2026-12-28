//! The host set-up of the `podman` kind (stage 4, piece 4.3-E): the
//! scripts that `openseat-hub containers setup --print` and
//! `containers recover --print` print for an operator to read and run as
//! root (C70, C88, C92, C98, C105).
//!
//! The Hub never runs them and never changes the host itself. Each script
//! is bash; it stops at the first step that fails (`set -eu` and a check
//! after each step), and it can be run twice. Every value a script takes
//! from the configuration, from a constant or from the host is checked
//! here first and written in one place, the block of variables at its top,
//! in single quotes; the rest of each script is fixed text.

use openseat_types::config::{HubConfig, PodmanConfig};
use openseat_types::podman::{
    CONF_CANARY_KEY, CONF_CANARY_VALUE, CONTAINERS_CONF, DATA_ROOT, DENIED_RANGES, DNS_ADDRESS,
    HUB_GROUP, HUB_USER, MOUNTS_FILE, Party, RUN_ROOT, RUN_ROOT_INODES, RUN_ROOT_SIZE_MIB,
    RUN_ROOT_UNIT, RUN_ROOT_USER_INODES, RUN_ROOT_USER_MIB, RUNTIME_GROUP, RUNTIME_HOME,
    SETUP_FILE, SETUP_VERSION, SUBID_COUNT, SUBID_FLOOR, TMPFILES_FILE, TREE_MODES,
    check_run_root_mount,
};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

// What the kind reads of its host, shared with the kind's checks at start
// (moved to `openseat_exec::podman::host` in 4.3-F).
pub use openseat_exec::podman::host::{
    addresses_from, host_addresses, host_rule_addresses, parse_fib_trie, parse_if_inet6,
    paths_apart, uid_in_passwd, volumes_apart,
};

/// What the scripts are made from: the keys of `[backends.podman]` that
/// the set-up needs, from the configuration's `podman` entry, or the
/// defaults when it has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The runtime's API socket; its directory is the set-up's.
    pub socket: PathBuf,
    /// The user that runs Podman.
    pub runtime_user: String,
    /// A Podman version outside 4.9.x that the set-up accepts (C100).
    pub accept_version: Option<String>,
    /// The directory of the entry's volumes, `<volumes_dir>/podman/<name>`
    /// (GX-27), or why there is none: the set-up then says so and does
    /// everything else (DL-19).
    pub volumes: Result<VolumesPlace, String>,
    /// `isolation.volume_gids`, the host's groups of the `systemd` kind's
    /// volumes: no subordinate id may be one of them (GX-66).
    pub helper_groups: Option<(u32, u32)>,
}

/// Where the set-up makes the directory of an entry's volumes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumesPlace {
    /// `storage.volumes_dir`: the operator's, and never made here.
    pub dir: PathBuf,
    /// The name of the entry: `<dir>/podman/<backend>` is made.
    pub backend: String,
    /// `server.data_dir` and `server.keys_dir`, which the script compares
    /// as the host resolves them when it runs.
    pub hub: [PathBuf; 2],
}

/// Why the set-up of a configuration without a `podman` entry makes no
/// directory for volumes.
const VOLUMES_NO_ENTRY: &str = "the configuration has no backend of kind podman, whose name that \
    directory has. Add the entry, then print the set-up again and run it";

impl Default for Settings {
    /// The defaults of `[backends.podman]`, which are the set-up's.
    fn default() -> Self {
        Self::from_config(&PodmanConfig::default())
    }
}

/// The first name of the socket's directory (C115(3)), as the
/// configuration's rules have it.
pub use openseat_types::podman::SOCKET_DIR_PREFIX;

impl Settings {
    /// The settings of a `podman` entry's `[backends.podman]` table.
    pub fn from_config(podman: &PodmanConfig) -> Self {
        Self {
            socket: podman.socket.clone(),
            runtime_user: podman.runtime_user.clone(),
            accept_version: podman.accept_version.clone(),
            volumes: Err(VOLUMES_NO_ENTRY.to_owned()),
            helper_groups: None,
        }
    }

    /// The settings of the entry `backend` of `config`, with what they
    /// take from the rest of the configuration.
    fn of(config: &HubConfig, backend: Option<(&str, &PodmanConfig)>) -> Self {
        let mut settings = match backend {
            Some((name, podman)) => Self {
                volumes: volumes_place(config, name, podman),
                ..Self::from_config(podman)
            },
            None => Self::default(),
        };
        settings.helper_groups = config.isolation.volume_gids.map(|[a, b]| (a, b));
        settings
    }

    /// The settings of a Hub: those of its `podman` entry (there is at
    /// most one), or the defaults when it has none.
    pub fn of_hub(config: &HubConfig) -> Self {
        let entry = config
            .backends
            .iter()
            .find_map(|entry| Some((entry.name.as_str(), entry.podman_settings()?)));
        Self::of(config, entry.as_ref().map(|(name, podman)| (*name, podman)))
    }

    /// The settings of the configuration's `podman` entry named
    /// `backend`, or of its only one when no name is given; the defaults
    /// when it has none. With two `podman` entries and no name, it asks
    /// which (C125(3)): the set-up of one is not the other's.
    pub fn of_entry(config: &HubConfig, backend: Option<&str>) -> Result<Self, String> {
        let entries: Vec<(&str, PodmanConfig)> = config
            .backends
            .iter()
            .filter_map(|entry| Some((entry.name.as_str(), entry.podman_settings()?)))
            .collect();
        match backend {
            Some(name) => entries
                .into_iter()
                .find(|(entry, _)| *entry == name)
                .map(|(name, podman)| Self::of(config, Some((name, &podman))))
                .ok_or_else(|| {
                    format!(
                        "the configuration has no `podman` entry named `{name}` in [[backends]]"
                    )
                }),
            None if entries.len() > 1 => Err(format!(
                "the configuration has {} `podman` entries ({}); say which one to set up with \
                 `--backend <name>`",
                entries.len(),
                entries
                    .iter()
                    .map(|(name, _)| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            None => Ok(Self::of_hub(config)),
        }
    }

    /// Refuses a value that a script cannot hold safely: the rules of
    /// [`openseat_types::podman::check_settings`], which the configuration
    /// applies too when the file is read (C125(3)).
    pub fn check(&self) -> Result<(), String> {
        openseat_types::podman::check_settings(
            &self.socket,
            &self.runtime_user,
            self.accept_version.as_deref(),
        )
    }

    /// The socket's directory.
    pub fn socket_dir(&self) -> &Path {
        openseat_types::podman::socket_dir(&self.socket)
    }
}

/// Where the volumes of the entry `name` are, or why it has none, as the
/// kind finds it at start.
fn volumes_place(
    config: &HubConfig,
    name: &str,
    podman: &PodmanConfig,
) -> Result<VolumesPlace, String> {
    let root = openseat_types::podman::volumes_root(config, name)?;
    let hub = [
        config.server.data_dir.clone(),
        config.server.keys_dir.clone(),
    ];
    volumes_apart(
        &root,
        &config.volumes_dir(),
        [&hub[0], &hub[1]],
        &podman.socket,
    )?;
    Ok(VolumesPlace {
        dir: config.volumes_dir(),
        backend: name.to_owned(),
        hub,
    })
}

/// A value in single quotes, for the shell. Every value the scripts take
/// is written this way, even those already checked.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// The helper's ids must be a real range: the set-up's subordinate range
/// avoids them (C105).
fn check_helper_range((first, last): (u32, u32)) -> Result<(), String> {
    if first == 0 || first > last {
        return Err(format!(
            "isolation.uid_range [{first}, {last}] is not a range of user ids"
        ));
    }
    Ok(())
}

/// The address rules' list: the two link-local ranges, then every
/// address of the host but loopback and those the ranges hold.
fn deny_list(addresses: &[IpAddr]) -> (String, usize) {
    let kept = host_rule_addresses(addresses);
    let mut list = DENIED_RANGES.join(" ");
    for address in &kept {
        let prefix = if address.is_ipv4() { 32 } else { 128 };
        list.push_str(&format!(" {address}/{prefix}"));
    }
    (list, kept.len())
}

// ---------------------------------------------------------------------------
// The scripts.

/// The top of every script: what it is, and the values it takes.
fn header(title: &str, purpose: &str, vars: &[(&str, String)]) -> String {
    let mut out = format!(
        "#!/bin/bash\n\
         # shellcheck disable=SC2034 # the scripts share one list of values\n\
         # {title}, for the `podman` kind of True Open Seat Hub.\n\
         # Printed by openseat-hub {version}; set-up version {SETUP_VERSION}.\n\
         #\n\
         {purpose}\
         #\n\
         # Read it before you run it. Run it as root: bash <this file>\n\
         # It stops at the first step that fails, and it can be run again.\n\
         # See docs/podman.md.\n\
         set -eu\n\
         umask 0022\n\
         export LC_ALL=C\n\
         PATH=/usr/sbin:/usr/bin:/sbin:/bin\n\
         export PATH\n\
         \n\
         # The values this script takes, from the Hub's configuration and its\n\
         # constants. Nothing below adds any other.\n",
        version = openseat_types::VERSION,
    );
    for (name, value) in vars {
        out.push_str(&format!("{name}={}\n", quote(value)));
    }
    out.push('\n');
    out
}

fn common_vars(s: &Settings) -> Vec<(&'static str, String)> {
    let volumes = s.volumes.as_ref().ok();
    vec![
        // Both empty: there is no directory for volumes.
        (
            "VOLUMES_DIR",
            volumes.map_or_else(String::new, |v| v.dir.display().to_string()),
        ),
        (
            "VOLUMES_BACKEND",
            volumes.map_or_else(String::new, |v| v.backend.clone()),
        ),
        ("SETUP_VERSION", SETUP_VERSION.to_string()),
        ("SETUP_MARK", SETUP_MARK.to_owned()),
        ("RUNTIME_USER", s.runtime_user.clone()),
        ("RUNTIME_GROUP", RUNTIME_GROUP.to_owned()),
        ("RUNTIME_HOME", RUNTIME_HOME.to_owned()),
        ("HUB_USER", HUB_USER.to_owned()),
        ("HUB_GROUP", HUB_GROUP.to_owned()),
        ("SOCKET", s.socket.display().to_string()),
        ("SOCKET_DIR", s.socket_dir().display().to_string()),
        ("DATA_ROOT", DATA_ROOT.to_owned()),
        ("RUN_ROOT", RUN_ROOT.to_owned()),
        ("TMPFILES_FILE", TMPFILES_FILE.to_owned()),
        ("SETUP_FILE", SETUP_FILE.to_owned()),
        ("SETUP_STATE", SETUP_STATE.to_owned()),
        ("RUNTIME_MAX_SEC", RUNTIME_MAX_SEC.to_string()),
        ("CONTAINERS_CONF", CONTAINERS_CONF.to_owned()),
        ("MOUNTS_FILE", MOUNTS_FILE.to_owned()),
        ("RUN_ROOT_UNIT", RUN_ROOT_UNIT.to_owned()),
        ("DENY_MARK", DENY_MARK.to_owned()),
    ]
}

fn address_vars(addresses: &[IpAddr]) -> Vec<(&'static str, String)> {
    let (deny, count) = deny_list(addresses);
    vec![
        ("ADDRESS_DENY", deny),
        ("ADDRESS_ALLOW", DNS_ADDRESS.to_owned()),
        ("ADDRESS_COUNT", count.to_string()),
    ]
}

/// The first line of every file the set-up writes: the undo removes a
/// file of the runtime user's only when it begins so.
const SETUP_MARK: &str = "# Made by the podman set-up of True Open Seat Hub; removed by its undo.";

/// The line the set-up writes before the runtime user's name in
/// `/etc/cron.deny` and `/etc/at.deny`: the undo removes the two lines,
/// and no other.
const DENY_MARK: &str = "# The next line: added by the podman set-up of True Open Seat Hub.";

/// The options of the runtime root's tmpfs (C115(2)).
fn run_root_options() -> String {
    format!("mode=0710,nosuid,nodev,noexec,size={RUN_ROOT_SIZE_MIB}m,nr_inodes={RUN_ROOT_INODES}")
}

/// The options added where the kernel's tmpfs has user quotas (Linux 6.6
/// and later; Documentation/filesystems/tmpfs.rst).
fn run_root_quota() -> String {
    format!(
        "usrquota,usrquota_block_hardlimit={RUN_ROOT_USER_MIB}m,\
         usrquota_inode_hardlimit={RUN_ROOT_USER_INODES}"
    )
}

/// The quota options of the probe mount that tells whether the kernel's
/// tmpfs has user quotas: limits no larger than the probe's size (E14).
const RUN_ROOT_QUOTA_PROBE: &str =
    "usrquota,usrquota_block_hardlimit=1m,usrquota_inode_hardlimit=64";

/// How long a transient unit the scripts start for the runtime user may
/// run, in seconds (F5): Podman's lock, which that user can hold, cannot
/// make the undo or the recovery wait for ever.
pub const RUNTIME_MAX_SEC: u32 = 600;

/// The set-up's own state (E5): the deny files it made, after its mark.
/// Read by the undo alone; 4.3-F reads [`SETUP_FILE`].
pub const SETUP_STATE: &str = "/etc/openseat/podman-setup.state";

/// Functions of every script.
const COMMON: &str = r#"# Every message is printed as text alone: a value the runtime user
# controls cannot send escape sequences to root's terminal.
printable() { printf '%s' "$*" | tr -cd '[:print:]'; }
say() { printf 'openseat podman set-up: %s\n' "$(printable "$*")"; }
die() { printf 'openseat podman set-up: %s\n' "$(printable "$*")" >&2; exit 1; }

need_root() {
  [ "$(id -u)" = 0 ] || die "run this script as root"
}

# The runtime user's id, or nothing when there is no such user.
runtime_uid() {
  local line uid
  line=$(getent passwd "$RUNTIME_USER") || return 0
  uid=$(printf '%s\n' "$line" | cut -d: -f3)
  case $uid in '' | *[!0-9]*) die "cannot read the user id of $RUNTIME_USER" ;; esac
  printf '%s\n' "$uid"
}

# Runs a command as the runtime user, as a service of the system's
# manager: without root's terminal and root's environment (C98). Standard
# input is the caller's: every caller gives a heredoc or /dev/null, never
# root's terminal. Its output reaches root's terminal only through pipes
# that pass printable text and line ends. Podman reads what the API
# service reads (E13): the set-up's containers.conf and its empty mounts
# file, where they are. The unit lies in system.slice, outside the
# runtime user's address rules, so it carries its own (F5): no address
# at all, since nothing it runs needs one; and a time limit, since that
# user can hold Podman's lock.
as_runtime() {
  local uid extra=()
  uid=$(runtime_uid)
  [ -n "$uid" ] || die "there is no user $RUNTIME_USER"
  if [ "$1" = /usr/bin/podman ]; then
    if [ -f "$CONTAINERS_CONF" ]; then extra+=(-p "Environment=CONTAINERS_CONF=$CONTAINERS_CONF"); fi
    if [ -f "$MOUNTS_FILE" ]; then
      shift
      set -- /usr/bin/podman "--default-mounts-file=$MOUNTS_FILE" "$@"
    fi
  fi
  systemd-run --quiet --wait --pipe --collect --uid="$RUNTIME_USER" \
    -p IPAddressDeny=any -p "RuntimeMaxSec=$RUNTIME_MAX_SEC" \
    -p "Environment=XDG_RUNTIME_DIR=/run/user/$uid" \
    -p "Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus" \
    ${extra[@]+"${extra[@]}"} \
    -p WorkingDirectory=/ -- "$@" 2> >(tr -cd '[:print:]\n' >&2) | tr -cd '[:print:]\n'
  return "${PIPESTATUS[0]}"
}

# The runtime user's own service manager.
user_manager() {
  systemctl --user -M "$RUNTIME_USER@" "$@"
}

# The directory of the drop-ins for the runtime user's manager.
dropin_dir() {
  local uid
  uid=$(runtime_uid)
  [ -n "$uid" ] || die "there is no user $RUNTIME_USER"
  printf '/etc/systemd/system/user@%s.service.d\n' "$uid"
}

# The directory of the drop-ins for the runtime user's slice, which holds
# its manager and every session of it (C115(5)).
slice_dropin_dir() {
  local uid
  uid=$(runtime_uid)
  [ -n "$uid" ] || die "there is no user $RUNTIME_USER"
  printf '/etc/systemd/system/user-%s.slice.d\n' "$uid"
}

# The socket's directory that the installed set-up made: the first `d`
# line of its tmpfiles.d file (C115(3)). Nothing when there is no such
# file of the set-up's.
installed_socket_dir() {
  local dir
  if ! [ -f "$TMPFILES_FILE" ] || [ -L "$TMPFILES_FILE" ]; then return 0; fi
  [ "$(head -n 1 -- "$TMPFILES_FILE")" = "$SETUP_MARK" ] || return 0
  dir=$(awk '$1 == "d" { print $2; exit }' "$TMPFILES_FILE")
  case $dir in
    "$RUN_ROOT" | /run/openseat-helper | /run/openseat-pam | /run/openseat-netns) ;;
    /run/openseat-*/* | *[!A-Za-z0-9._/-]*) ;;
    /run/openseat-?*) printf '%s\n' "$dir"; return 0 ;;
  esac
  die "$TMPFILES_FILE names $dir as the socket's directory, which is not one the set-up makes"
}

# enter_volumes: into the directory of the volumes of every podman entry,
# and no other: storage.volumes_dir may be of the Hub's user, who can put a
# link or another directory in the place of what is in it at any time.
# What is done in the directory entered is done there, whatever its name
# leads to later.
enter_volumes() {
  cd -P -- "$VOLUMES_DIR/podman" 2>/dev/null && [ "$(/bin/pwd -P)" = "$VOLUMES_DIR/podman" ]
}

# Where the set-up's units and drop-ins are.
systemd_dir() {
  printf '/etc/systemd/system\n'
}

# state_has LINE: the set-up's state file holds LINE (E5).
state_has() {
  [ -f "$SETUP_STATE" ] && ! [ -L "$SETUP_STATE" ] && grep -qxF -- "$1" "$SETUP_STATE"
}
"#;

/// Functions of the scripts that write.
const WRITING: &str = r#"
# write_file PATH MODE: standard input into PATH, root's, whole or not at
# all. CHANGED is 1 when the content is new.
write_file() {
  local new="$1.openseat-new"
  rm -f -- "$new"
  cat >"$new"
  chown root:root -- "$new"
  chmod "$2" -- "$new"
  if [ -f "$1" ] && [ ! -L "$1" ] && cmp -s -- "$new" "$1"; then
    rm -f -- "$new"
    chmod "$2" -- "$1"
    CHANGED=0
  else
    mv -f -- "$new" "$1"
    CHANGED=1
  fi
}

# make_dir PATH MODE: a directory of root's.
make_dir() {
  install -d -m "$2" -o root -g root -- "$1"
}

# Step 5 (C92, C115(5)): the address rules on the runtime user's manager
# and on its slice, which also holds every session of that user. No
# process there, pasta's included, reaches a link-local address, a known
# metadata address or an address of this host but loopback; DNS comes
# through 169.254.1.1. They apply to new connections at `daemon-reload`,
# without a restart (N6-b). `--network-rules` prints this step alone.
# Jobs of cron and at would run elsewhere: step 11 refuses them.
step_network() {
  local uid place shown entry
  uid=$(runtime_uid)
  for place in "$(dropin_dir):Service" "$(slice_dropin_dir):Slice"; do
    make_dir "${place%:*}" 0755
    write_file "${place%:*}/openseat-network.conf" 0644 <<EOF
$SETUP_MARK
# The addresses of this host when it was printed. When they change, print
# this step again with: openseat-hub containers setup --print --network-rules
[${place##*:}]
IPAddressDeny=$ADDRESS_DENY
IPAddressAllow=$ADDRESS_ALLOW
EOF
  done
  systemctl daemon-reload
  for place in "user@$uid.service" "user-$uid.slice"; do
    shown=$(systemctl show --property=IPAddressDeny --value -- "$place")
    for entry in $ADDRESS_DENY; do
      case " $shown " in
        *" $entry "*) ;;
        *) die "systemd did not take the address rules for $place: $entry is missing; it shows: $shown" ;;
      esac
    done
  done
  check_allow_lists "$uid"
  say "step 5: the address rules deny link-local and metadata addresses and $ADDRESS_COUNT addresses of this host"
}

# check_allow_lists UID (E2): the allow lists on the way to the runtime
# user's manager, which are its own (with every drop-in of user@.service)
# and those of each slice above it up to -.slice, allow nothing the rules
# deny. An allow list on a slice opens the deny lists of the units below
# it (systemd.resource-control(5)); one on the manager's unit alone does
# not while the slice has the rules too, and is refused anyway, which
# fails closed. The DNS address is the set-up's own.
check_allow_lists() {
  local unit units='' seen=' ' allowed found n=0
  unit="user@$1.service"
  while [ -n "$unit" ] && [ "$n" -lt 16 ]; do
    units="$units $unit"
    n=$((n + 1))
    [ "$unit" != -.slice ] || break
    unit=$(systemctl show --property=Slice --value -- "$unit")
  done
  for unit in $units "user-$1.slice" user.slice -.slice; do
    case $seen in *" $unit "*) continue ;; esac
    seen="$seen$unit "
    allowed=$(systemctl show --property=IPAddressAllow --value -- "$unit")
    # F2: awk's own status, and its last line, or the check fails closed.
    # shellcheck disable=SC2086 # one entry a word
    found=$(printf '%s\n' $allowed | allow_overlaps $ADDRESS_DENY) ||
      die "could not check the allow list of $unit (awk failed); nothing is allowed until it can be"
    case $found in
      "$ALLOW_CHECKED" | *"
$ALLOW_CHECKED") found=${found%"$ALLOW_CHECKED"} ;;
      *) die "could not check the allow list of $unit (awk ended early); nothing is allowed until it can be" ;;
    esac
    found=$(printf '%s' "$found" | tr '\n' ' ')
    found=${found% }
    [ -z "$found" ] ||
      die "$unit allows ${found% }, which the address rules deny: systemd lets through what any allow list on the way allows, whatever the deny lists say. Remove that IPAddressAllow= (systemctl cat -- $unit shows where it is set), then run this again"
  done
}

# allow_overlaps DENY...: of the entries of an allow list on standard
# input, one a line, each that shares an address with an entry of DENY,
# or that cannot be read; ADDRESS_ALLOW, the set-up's own, aside. Its
# last line is ALLOW_CHECKED when it read the whole list.
allow_overlaps() {
  awk -v deny="$*" -v own="$ADDRESS_ALLOW" -v mark="$ALLOW_CHECKED" '
    function hex(s,   i, v, d) {
      if (s == "" || length(s) > 4) return -1
      v = 0
      for (i = 1; i <= length(s); i++) {
        d = index("0123456789abcdef", tolower(substr(s, i, 1))) - 1
        if (d < 0) return -1
        v = v * 16 + d
      }
      return v
    }
    # G[1..] the address as numbers of 16 bits; their count, 2 for IPv4
    # and 8 for IPv6, or 0 for a form it cannot read.
    function groups(a,   q, n, i, k, at, h, t, hp, tp, nh, nt, v4) {
      split("", G)
      if (index(a, ":") == 0) {
        if (a !~ /^[0-9]+[.][0-9]+[.][0-9]+[.][0-9]+$/) return 0
        split(a, q, ".")
        for (i = 1; i <= 4; i++) if (q[i] + 0 > 255) return 0
        G[1] = q[1] * 256 + q[2]; G[2] = q[3] * 256 + q[4]
        return 2
      }
      if (a ~ /[^0-9A-Fa-f:.]/) return 0
      if (index(a, ".") > 0) {
        n = split(a, q, ":"); v4 = q[n]
        if (v4 !~ /^[0-9]+[.][0-9]+[.][0-9]+[.][0-9]+$/) return 0
        split(v4, q, ".")
        for (i = 1; i <= 4; i++) if (q[i] + 0 > 255) return 0
        a = substr(a, 1, length(a) - length(v4)) sprintf("%x:%x", q[1] * 256 + q[2], q[3] * 256 + q[4])
      }
      at = index(a, "::")
      if (at > 0) {
        h = substr(a, 1, at - 1); t = substr(a, at + 2)
        if (index(t, "::") > 0) return 0
        nh = (h == "") ? 0 : split(h, hp, ":")
        nt = (t == "") ? 0 : split(t, tp, ":")
        if (nh + nt > 7) return 0
        k = 0
        for (i = 1; i <= nh; i++) G[++k] = hex(hp[i])
        for (i = 1; i <= 8 - nh - nt; i++) G[++k] = 0
        for (i = 1; i <= nt; i++) G[++k] = hex(tp[i])
      } else {
        if (split(a, hp, ":") != 8) return 0
        for (i = 1; i <= 8; i++) G[i] = hex(hp[i])
      }
      for (i = 1; i <= 8; i++) if (G[i] < 0) return 0
      return 8
    }
    # load(ENTRY): G and P for ADDRESS/PREFIX; the count of G, or 0.
    function load(e,   s, p, n) {
      s = index(e, "/")
      if (s > 0) {
        p = substr(e, s + 1); e = substr(e, 1, s - 1)
        if (p !~ /^[0-9]+$/) return 0
      }
      n = groups(e)
      if (n == 0) return 0
      if (s == 0) p = n * 16
      if (p + 0 > n * 16) return 0
      P = p + 0
      return n
    }
    # 1 when the two share an address, 0 when not, -1 when one cannot
    # be read.
    function overlaps(x, y,   nx, px, ny, py, i, m, bits, d) {
      nx = load(x); px = P
      for (i = 1; i <= nx; i++) X[i] = G[i]
      ny = load(y); py = P
      if (nx == 0 || ny == 0) return -1
      if (nx != ny) return 0
      m = (px < py) ? px : py
      for (i = 1; i <= nx; i++) {
        bits = m - 16 * (i - 1)
        if (bits <= 0) return 1
        if (bits >= 16) { if (X[i] != G[i]) return 0; continue }
        d = 2 ^ (16 - bits)
        return int(X[i] / d) == int(G[i] / d)
      }
      return 1
    }
    BEGIN { nd = split(deny, D, " ") }
    $0 == "" || $0 == own { next }
    {
      for (j = 1; j <= nd; j++) if (overlaps($0, D[j]) != 0) { print $0; next }
    }
    END { print mark }'
}

ALLOW_CHECKED='#checked'

"#;

/// The steps of the set-up (§2's table), and the subordinate range rule.
const SETUP_STEPS: &str = r#"
# Before anything: a host the kind can run on (C68, C100). The set-up
# refuses what it cannot change.
check_host() {
  local version
  [ -d /run/systemd/system ] || die "systemd is not the service manager of this host; the podman kind needs it"
  [ "$(stat -fc %T /sys/fs/cgroup)" = cgroup2fs ] ||
    die "this host does not use control groups version 2 alone (it has version 1 or a hybrid); the podman kind refuses it"
  if [ -r /sys/fs/selinux/enforce ] && [ "$(cat /sys/fs/selinux/enforce)" = 1 ]; then
    die "SELinux is enforcing on this host; the podman kind refuses it (docs/podman.md)"
  fi
  [ -x /usr/bin/podman ] || die "/usr/bin/podman is missing: install the distribution's package (apt install podman)"
  version=$(/usr/bin/podman --version </dev/null)
  version=${version##* }
  [ -n "$version" ] || die "cannot read the version of /usr/bin/podman"
  case $version in
    4.9.*) ;;
    *) [ "$version" = "$ACCEPT_VERSION" ] || die "Podman $version is not a tested version (4.9.x); see accept_version in docs/podman.md" ;;
  esac
  [ -x /usr/bin/newuidmap ] && [ -x /usr/bin/newgidmap ] ||
    die "newuidmap or newgidmap is missing: install the package uidmap"
  getent passwd "$HUB_USER" >/dev/null || die "there is no user $HUB_USER: install the package openseat-hub first"
  getent group "$HUB_GROUP" >/dev/null || die "there is no group $HUB_GROUP: install the package openseat-hub first"
  [ -d "$(dirname "$SETUP_FILE")" ] || die "$(dirname "$SETUP_FILE") is missing: install the package openseat-hub first"
}

# Step 1 (C70): a user of its own, in a group of its own, with a closed
# home for Podman's storage and no login shell. Not in the Hub's group.
step_user() {
  local line uid gid home group_gid hub_uid shell groups members others
  if ! getent group "$RUNTIME_GROUP" >/dev/null; then
    groupadd --system -- "$RUNTIME_GROUP"
  fi
  if ! getent passwd "$RUNTIME_USER" >/dev/null; then
    # An old home holds Podman's storage owned by an earlier user's ids,
    # which may now be another user's.
    if [ -e "$RUNTIME_HOME" ] || [ -L "$RUNTIME_HOME" ]; then
      die "$RUNTIME_HOME exists, but there is no user $RUNTIME_USER: it is the home of an earlier runtime user. Remove it (rm -rf --one-file-system $RUNTIME_HOME) or move it away, then run this script again"
    fi
    useradd --system --gid "$RUNTIME_GROUP" --home-dir "$RUNTIME_HOME" --create-home \
      --shell /usr/sbin/nologin -- "$RUNTIME_USER"
  fi
  line=$(getent passwd "$RUNTIME_USER") || die "useradd did not make $RUNTIME_USER"
  uid=$(runtime_uid)
  gid=$(printf '%s\n' "$line" | cut -d: -f4)
  home=$(printf '%s\n' "$line" | cut -d: -f6)
  shell=$(printf '%s\n' "$line" | cut -d: -f7)
  group_gid=$(getent group "$RUNTIME_GROUP" | cut -d: -f3)
  hub_uid=$(getent passwd "$HUB_USER" | cut -d: -f3)
  [ "$uid" != 0 ] || die "$RUNTIME_USER has the user id 0"
  [ "$uid" != "$hub_uid" ] || die "$RUNTIME_USER has the user id of $HUB_USER"
  [ "$gid" = "$group_gid" ] || die "the primary group of $RUNTIME_USER is not $RUNTIME_GROUP; change it, or choose another runtime user"
  [ "$home" = "$RUNTIME_HOME" ] || die "the home of $RUNTIME_USER is $home, not $RUNTIME_HOME; change it, or choose another runtime user"
  case $shell in
    /usr/sbin/nologin | /sbin/nologin | /usr/bin/false | /bin/false) ;;
    *) die "$RUNTIME_USER has the login shell $shell; it must have none: usermod --shell /usr/sbin/nologin $RUNTIME_USER" ;;
  esac
  groups=$(id -nG -- "$RUNTIME_USER")
  if printf '%s\n' "$groups" | tr ' ' '\n' | grep -qx -- "$HUB_GROUP"; then
    die "$RUNTIME_USER is a member of the group $HUB_GROUP; it must not be (C70): remove it with gpasswd -d $RUNTIME_USER $HUB_GROUP"
  fi
  [ "$groups" = "$RUNTIME_GROUP" ] ||
    die "$RUNTIME_USER is in the groups $groups; it must be in $RUNTIME_GROUP alone: remove each other with gpasswd -d $RUNTIME_USER GROUP"
  members=$(getent group "$RUNTIME_GROUP" | cut -d: -f4)
  [ -z "$members" ] ||
    die "the group $RUNTIME_GROUP has the members $members; it must have none (they would enter the kind's directories): remove each with gpasswd -d USER $RUNTIME_GROUP"
  others=$(getent passwd | awk -F: -v g="$group_gid" -v u="$RUNTIME_USER" '$4 == g && $1 != u { printf "%s ", $1 }')
  [ -z "$others" ] ||
    die "the users $others have $RUNTIME_GROUP as their primary group; no other user may"
  install -d -m 0700 -o "$RUNTIME_USER" -g "$RUNTIME_GROUP" -- "$RUNTIME_HOME"
  say "step 1: the user $RUNTIME_USER (id $uid) in the group $RUNTIME_GROUP, home $RUNTIME_HOME"
}

# deny_add FILE: the runtime user's name in FILE, after DENY_MARK, unless
# FILE names it already. FILE is made when it is missing; its other lines,
# owner and mode are kept.
deny_add() {
  local new="$1.openseat-new"
  if [ -L "$1" ] || { [ -e "$1" ] && ! [ -f "$1" ]; }; then die "$1 is not a plain file"; fi
  if [ -f "$1" ] && grep -qxF -- "$RUNTIME_USER" "$1"; then return 0; fi
  rm -f -- "$new"
  if [ -f "$1" ]; then cp -p -- "$1" "$new"; else install -m 0644 -o root -g root /dev/null "$new"; fi
  if [ -s "$new" ] && [ -n "$(tail -c 1 -- "$new")" ]; then printf '\n' >>"$new"; fi
  printf '%s\n%s\n' "$DENY_MARK" "$RUNTIME_USER" >>"$new"
  mv -f -- "$new" "$1"
}

# state_add [LINE]: the set-up's state file, with LINE added once (E5).
state_add() {
  local now
  if [ -f "$SETUP_STATE" ] && ! [ -L "$SETUP_STATE" ]; then now=$(cat -- "$SETUP_STATE"); else now=$SETUP_MARK; fi
  if [ -n "${1-}" ] && ! printf '%s\n' "$now" | grep -qxF -- "$1"; then now=$(printf '%s\n%s' "$now" "$1"); fi
  printf '%s\n' "$now" | write_file "$SETUP_STATE" 0644
}

# Where cron and at keep users' jobs: Debian's and Ubuntu's, and those of
# the Rocky family.
job_spools() {
  printf '%s\n' /var/spool/cron/crontabs /var/spool/cron /var/spool/cron/atjobs /var/spool/at
}

# No job of the runtime user waits (E5): cron and at run a job that is
# already there, whatever the deny files say now.
check_job_spools() {
  local dir found=
  while read -r dir; do
    if ! [ -d "$dir" ] || [ -L "$dir" ]; then continue; fi
    found="$found$(find "$dir" -mindepth 1 -maxdepth 1 \( -name "$RUNTIME_USER" -o -user "$RUNTIME_USER" \) -print | tr '\n' ' ')"
  done < <(job_spools)
  [ -z "$found" ] ||
    die "jobs of $RUNTIME_USER wait for cron or at, and would run without the address rules: $found. Remove them (crontab -r -u $RUNTIME_USER; atq and atrm, as root), then run this script again"
}

# job_package FILE: the package that installed FILE, by dpkg or rpm, or
# nothing.
job_package() {
  local name=
  if command -v dpkg-query >/dev/null 2>&1; then
    # One owner, no diversion: "PACKAGE: PATH" on one line.
    name=$(dpkg-query -S -- "$1" 2>/dev/null) || name=
    case $name in
      *"
"* | diversion* | *", "*) name= ;;
      *": $1") name=${name%": $1"} ;;
      *) name= ;;
    esac
  elif command -v rpm >/dev/null 2>&1; then
    name=$(rpm -qf --queryformat '%{NAME}\n' -- "$1" 2>/dev/null) || name=
  fi
  case $name in *[!A-Za-z0-9.+_-]*) name= ;; esac
  printf '%s\n' "$name"
}

# deny_job TOOL PROGRAM ALLOW DENY (E5): the runtime user may not use TOOL,
# and nobody else's use of it changes. An allow file that does not name
# the user refuses it already. An existing deny file gets its line. When
# neither file exists, what that means depends on the program: Debian's
# cron (the package cron) lets every user, so the deny file is made and
# recorded; at (the package at, of Debian, Ubuntu and the Rocky family)
# lets root alone, so nothing changes. For any other program the set-up
# cannot tell, changes nothing, and says what to check.
deny_job() {
  local tool=$1 program=$2 allow=$3 deny=$4 package
  if [ -L "$allow" ] || { [ -e "$allow" ] && ! [ -f "$allow" ]; }; then die "$allow is not a plain file"; fi
  if [ -f "$allow" ]; then
    if grep -qxF -- "$RUNTIME_USER" "$allow"; then
      die "$allow names $RUNTIME_USER; remove it there: its jobs would run without the address rules"
    fi
    say "$tool: $allow does not name $RUNTIME_USER, which may therefore not use $tool"
    return 0
  fi
  if [ -e "$deny" ] || [ -L "$deny" ]; then
    deny_add "$deny"
    say "$tool: $RUNTIME_USER is in $deny"
    return 0
  fi
  if ! [ -e "$program" ]; then
    say "WARNING: $tool is not installed ($program), and neither $allow nor $deny exists: nothing changed. If you install $tool, run this script again"
    JOBS_UNSURE="${JOBS_UNSURE:-} $tool"
    return 0
  fi
  package=$(job_package "$program")
  case "$tool:$package" in
    cron:cron)
      state_add "created $deny"
      deny_add "$deny"
      say "$tool: made $deny with $RUNTIME_USER alone (Debian's cron lets every user use it when neither file exists)"
      ;;
    at:at)
      say "$tool: neither $allow nor $deny exists, so root alone may use at (at(1)); nothing changed"
      ;;
    *)
      say "WARNING: $program is of ${package:-no package this script knows}, and neither $allow nor $deny exists: nothing changed. Read its manual page for what that means; unless it refuses every user but root, add $RUNTIME_USER to $deny"
      JOBS_UNSURE="${JOBS_UNSURE:-} $tool"
      ;;
  esac
}

# Step 11 (C115(5)): no cron or at job of the runtime user. Such a job
# runs outside its manager and its slice, without the address rules.
step_jobs() {
  JOBS_UNSURE=
  state_add
  check_job_spools
  deny_job cron /usr/bin/crontab /etc/cron.allow /etc/cron.deny
  deny_job at /usr/bin/at /etc/at.allow /etc/at.deny
  if [ -n "$JOBS_UNSURE" ]; then
    say "step 11: done, but check the WARNING for$JOBS_UNSURE above"
  else
    say "step 11: $RUNTIME_USER may use neither cron nor at"
  fi
}

# Whether this kernel's tmpfs takes user quotas, by a small mount with
# limits no larger than its size: QUOTA is yes or no. A probe mount that
# cannot be undone stops the script (E14).
tmpfs_has_quota() {
  local probe
  probe=$(mktemp -d)
  QUOTA=no
  if mount -t tmpfs -o "size=1m,$RUN_ROOT_QUOTA_PROBE" openseat-probe "$probe" 2>/dev/null; then
    QUOTA=yes
    umount -- "$probe" || die "could not unmount the probe mount at $probe; unmount it (umount $probe)"
  fi
  rmdir -- "$probe"
}

# run_root_form FSTYPE VFS_OPTIONS FS_OPTIONS: a mount's options in one
# fixed form, to compare the live mount with what this set-up wants (F7):
# the flags, the limits in bytes and inodes (a limit the kernel leaves out
# is its default, half of the memory), the mode, and the user quotas.
run_root_form() {
  awk -v t="$1" -v vfs="$2" -v fs="$3" -v mem="$(awk '$1 == "MemTotal:" { printf "%.0f\n", $2 * 1024; exit }' /proc/meminfo 2>/dev/null)" '
    function num(v,   u) {
      u = tolower(substr(v, length(v)))
      if (u == "k") return substr(v, 1, length(v) - 1) * 1024
      if (u == "m") return substr(v, 1, length(v) - 1) * 1048576
      if (u == "g") return substr(v, 1, length(v) - 1) * 1073741824
      return v + 0
    }
    BEGIN {
      n = split(vfs "," fs, o, ",")
      for (i = 1; i <= n; i++) {
        k = o[i]; v = ""
        if (index(k, "=")) { v = substr(k, index(k, "=") + 1); k = substr(k, 1, index(k, "=") - 1) }
        if (k == "nosuid" || k == "nodev" || k == "noexec" || k == "usrquota") F[k] = 1
        else if (k != "") V[k] = v
      }
      size = ("size" in V) ? num(V["size"]) : mem / 2
      inodes = ("nr_inodes" in V) ? num(V["nr_inodes"]) : -1
      mode = ("mode" in V) ? V["mode"] + 0 : "default"
      q = "none"
      if ("usrquota" in F) q = sprintf("%.0f/%.0f", num(V["usrquota_block_hardlimit"]), num(V["usrquota_inode_hardlimit"]))
      printf "%s nosuid=%d nodev=%d noexec=%d size=%.0f inodes=%.0f mode=%s quota=%s\n", t, F["nosuid"], F["nodev"], F["noexec"], size, inodes, mode, q
    }'
}

# The runtime root's mount as the kernel has it now, in that form.
run_root_live() {
  local line fstype vfs fs
  line=$(findmnt -n -r -o FSTYPE,VFS-OPTIONS,FS-OPTIONS --mountpoint "$RUN_ROOT" | tail -n 1)
  read -r fstype vfs fs <<<"$line"
  run_root_form "$fstype" "$vfs" "$fs"
}

# What this set-up mounts, in the same form.
run_root_wanted() {
  run_root_form tmpfs "$RUN_ROOT_WANTED" "$RUN_ROOT_WANTED"
}

# The mount unit takes no drop-in (F7): what it mounts is what the
# unit file says.
check_run_root_dropins() {
  local paths
  paths=$(systemctl show --property=DropInPaths --value -- "$RUN_ROOT_UNIT")
  [ -z "$paths" ] ||
    die "$RUN_ROOT_UNIT has drop-ins ($paths), which can change how the runtime root is mounted; remove them, then run this script again"
}

# The unit of the runtime root, with the options RUN_ROOT_WANTED.
run_root_unit() {
  cat <<EOF
$SETUP_MARK
# The kind's runtime root (C115(2)): mounted before local-fs.target, and so
# before systemd-tmpfiles-setup.service makes the directories in it.
[Unit]
Description=The runtime root of the podman kind of True Open Seat Hub
DefaultDependencies=no
Conflicts=umount.target
Before=local-fs.target umount.target systemd-tmpfiles-setup.service

[Mount]
What=tmpfs
Where=$RUN_ROOT
Type=tmpfs
Options=$RUN_ROOT_WANTED

[Install]
WantedBy=local-fs.target
EOF
}

# Before anything is installed (C115(2), E4): the options this kernel
# takes. A runtime root that is mounted otherwise than this run would
# mount it is not changed under running containers. One that is no mount
# point and holds anything but the empty directories tmpfiles makes would
# be hidden by the mount, with what containers use there.
check_run_root() {
  local unit left
  unit="$(systemd_dir)/$RUN_ROOT_UNIT"
  tmpfs_has_quota
  RUN_ROOT_WANTED=$RUN_ROOT_OPTIONS
  if [ "$QUOTA" = yes ]; then RUN_ROOT_WANTED="$RUN_ROOT_WANTED,$RUN_ROOT_QUOTA"; fi
  check_run_root_dropins
  if mountpoint -q -- "$RUN_ROOT"; then
    if ! [ -f "$unit" ] || [ -L "$unit" ] || ! run_root_unit | cmp -s -- - "$unit" ||
      [ "$(run_root_live)" != "$(run_root_wanted)" ]; then
      die "$RUN_ROOT is mounted as $(run_root_live), and this set-up would mount it otherwise ($RUN_ROOT_WANTED). Stop the Hub; then run systemctl stop '$RUN_ROOT_UNIT', which stops the manager of $RUNTIME_USER and every container of it; then run this script again"
    fi
  elif [ -e "$RUN_ROOT" ] || [ -L "$RUN_ROOT" ]; then
    if [ -L "$RUN_ROOT" ] || ! [ -d "$RUN_ROOT" ]; then
      die "$RUN_ROOT is not a directory; remove it, then run this script again"
    fi
    left=$(find "$RUN_ROOT" -mindepth 1 \! \( -type d -empty \( -path "$RUN_ROOT/i" -o -path "$RUN_ROOT/h" -o -path "$RUN_ROOT/b" \) \) -print -quit)
    [ -z "$left" ] ||
      die "$RUN_ROOT holds $left and is no mount point: the set-up's tmpfs would hide it. Stop the Hub and the manager of $RUNTIME_USER (systemctl stop user@UID.service), remove it (rm -rf --one-file-system $RUN_ROOT), then run this script again"
  fi
}

# Step 12 (C115(2)): a tmpfs of its own at the kind's runtime root, at
# once and at every boot, before tmpfiles makes the directories in it:
# what containers write there never fills the host's /run. It has a size
# and an inode limit and, where the kernel's tmpfs has user quotas, a
# default limit per user. check_run_root chose the options.
step_run_root() {
  local got
  write_file "$(systemd_dir)/$RUN_ROOT_UNIT" 0644 < <(run_root_unit)
  systemctl daemon-reload
  systemctl enable --now -- "$RUN_ROOT_UNIT"
  check_run_root_dropins
  got=$(run_root_live)
  [ "$got" = "$(run_root_wanted)" ] ||
    die "$RUN_ROOT is not mounted as the set-up mounts it after $RUN_ROOT_UNIT started: it is $got, not $(run_root_wanted)"
  if [ "$QUOTA" = no ]; then
    say "WARNING: this kernel's tmpfs has no user quotas (they came with Linux 6.6): only the total bound holds, and one space can use up the runtime root for the others (docs/podman.md)"
  fi
  say "step 12: a tmpfs of its own at $RUN_ROOT, as mounted: $got"
}

# The set-up's socket directory is new, or the one this set-up made
# (C115(3)): tmpfiles would give any directory it names to the runtime
# user.
check_socket_dir() {
  local installed got
  installed=$(installed_socket_dir)
  if [ -n "$installed" ] && [ "$installed" != "$SOCKET_DIR" ]; then
    die "the set-up made $installed for the socket, and this script names $SOCKET_DIR. Run the undo printed with the earlier configuration first, or name that socket again"
  fi
  if [ -e "$SOCKET_DIR" ] || [ -L "$SOCKET_DIR" ]; then
    [ "$installed" = "$SOCKET_DIR" ] ||
      die "$SOCKET_DIR exists, and this set-up did not make it; name another socket directory"
    got=$(stat -c '%F %U' -- "$SOCKET_DIR")
    [ "$got" = "directory $RUNTIME_USER" ] || die "$SOCKET_DIR is a $got, not a directory of $RUNTIME_USER"
  fi
}

# Before anything is installed (GX-27, DL-19): the directory of volumes is
# there, on no path with a link, and in none of the Hub's own directories
# as this host resolves them. It is the operator's: a directory made here
# would lie on another file system when that of the volumes is not mounted.
check_volumes_dir() {
  local at own
  [ -n "$VOLUMES_DIR" ] || return 0
  if ! [ -e "$VOLUMES_DIR" ] && ! [ -L "$VOLUMES_DIR" ]; then
    die "$VOLUMES_DIR (storage.volumes_dir) is not there. Mount its file system, or make it: install -d -m 0711 -o $HUB_USER -g $HUB_GROUP $VOLUMES_DIR; then run this script again"
  fi
  at=$(realpath -e -- "$VOLUMES_DIR") || die "cannot resolve $VOLUMES_DIR (storage.volumes_dir)"
  [ "$at" = "$VOLUMES_DIR" ] ||
    die "$VOLUMES_DIR (storage.volumes_dir) leads through a link to $at; name the directory itself, with no link in its path, then print this script again"
  [ -d "$VOLUMES_DIR" ] || die "$VOLUMES_DIR (storage.volumes_dir) is not a directory"
  for own in "$VOLUMES_NOT_DATA" "$VOLUMES_NOT_KEYS"; do
    own=$(realpath -m -- "$own") || die "cannot resolve the Hub's directories"
    case "$at/" in "$own"/*) die "$VOLUMES_DIR (storage.volumes_dir) is in the Hub's own directory $own, which $RUNTIME_USER cannot enter; name a directory outside it, then print this script again" ;; esac
    case "$own/" in "$at/podman/$VOLUMES_BACKEND"/*) die "the Hub's own directory $own is in the directory for volumes; name another storage.volumes_dir, then print this script again" ;; esac
  done
}

# Step 13 (GX-27): the directory of the volumes of this backend, the
# runtime user's alone. The one around it is root's, so that nobody else
# puts anything in the place of what is in it.
step_volumes() {
  local root got mode
  if [ -z "$VOLUMES_DIR" ]; then
    say "WARNING: step 13: this backend has no volumes for galaxies, and everything else works: $VOLUMES_NONE"
    return 0
  fi
  root=$VOLUMES_DIR/podman/$VOLUMES_BACKEND
  (
    if ! [ -e "$VOLUMES_DIR/podman" ] && ! [ -L "$VOLUMES_DIR/podman" ]; then
      mkdir -m 0711 -- "$VOLUMES_DIR/podman"
    fi
    enter_volumes || die "$VOLUMES_DIR/podman is not a directory, or a link leads to it; move it away, then run this script again"
    got=$(stat -c '%U %a' -- .)
    mode=${got#* }
    case $mode in '' | *[!0-7]*) die "cannot read the mode of $VOLUMES_DIR/podman: $got" ;; esac
    [ "${got%% *}" = root ] && [ $((8#$mode & 8#022)) = 0 ] ||
      die "$VOLUMES_DIR/podman is $got: it must be root's and writable by root alone. If it is not of this set-up, move it away; then run this script again"
    if [ $((8#$mode & 8#011)) != $((8#011)) ]; then chmod 0711 -- .; fi
    if ! [ -e "./$VOLUMES_BACKEND" ] && ! [ -L "./$VOLUMES_BACKEND" ]; then
      install -d -m 0700 -o "$RUNTIME_USER" -g "$RUNTIME_GROUP" -- "./$VOLUMES_BACKEND"
    fi
    got=$(stat -c '%F %U' -- "./$VOLUMES_BACKEND")
    [ "$got" = "directory $RUNTIME_USER" ] ||
      die "$root is a $got, not a directory of $RUNTIME_USER. It may hold the volumes of an earlier runtime user: look, and move it away, then run this script again"
    got=$(stat -c '%G %a' -- "./$VOLUMES_BACKEND")
    mode=${got##* }
    case $mode in '' | *[!0-7]*) die "cannot read the mode of $root: $got" ;; esac
    if [ "${got% *}" != "$RUNTIME_GROUP" ]; then chgrp -- "$RUNTIME_GROUP" "./$VOLUMES_BACKEND"; fi
    if [ $((8#$mode & 8#777)) != $((8#700)) ]; then chmod 0700 -- "./$VOLUMES_BACKEND"; fi
  )
  as_runtime /bin/sh -c '[ -w "$1" ] && [ -x "$1" ]' sh "$root" </dev/null ||
    die "$RUNTIME_USER cannot write in $root: every directory on the way must let others pass (chmod o+x), and its file system must be writable; then run this script again"
  say "step 13: the volumes of this backend in $root, of $RUNTIME_USER alone"
}

# choose_subids SUBUID SUBGID IDS UID: the runtime user's subordinate
# range (C70, C105). Prints "keep START" for the one it has, "new START"
# for the lowest free one at SUBID_FLOOR plus a multiple of SUBID_COUNT,
# or "refuse REASON". A range of the user is refused when it is not one
# range of SUBID_COUNT ids, the same for users and groups, or when it
# overlaps another owner's range, the helper's ids, the groups the helper
# gives to volumes (GX-66) or any id of the user
# database (IDS: one number per line). A new range avoids all of those.
choose_subids() {
  {
    sed 's/^/U:/' -- "$1"
    sed 's/^/G:/' -- "$2"
    sed 's/^/I:/' -- "$3"
  } | awk -v user="$RUNTIME_USER" -v uid="$4" -v floor="$SUBID_FLOOR" -v count="$SUBID_COUNT" \
      -v hf="$HELPER_FIRST" -v hl="$HELPER_LAST" -v vf="$GROUPS_FIRST" -v vl="$GROUPS_LAST" '
    function clash(s,   e, i) {
      e = s + count - 1
      if (hf <= e && hl >= s) return sprintf("the ids %.0f-%.0f of the helper (isolation.uid_range)", hf, hl)
      if (vf != "" && vf + 0 <= e && vl + 0 >= s) return sprintf("the groups %.0f-%.0f of volumes (isolation.volume_gids)", vf, vl)
      for (i = 1; i <= no; i++)
        if (os[i] <= e && oe[i] >= s) return "the subordinate ids of " oo[i] " in " of[i]
      for (i = 1; i <= ni; i++)
        if (ids[i] >= s && ids[i] <= e) return sprintf("the id %.0f of the user database", ids[i])
      return ""
    }
    {
      tag = substr($0, 1, 1); rest = substr($0, 3)
      if (tag == "I") { if (rest ~ /^[0-9]+$/) ids[++ni] = rest + 0; next }
      if (rest ~ /^[ \t]*(#|$)/) next
      file = (tag == "U") ? "/etc/subuid" : "/etc/subgid"
      if (split(rest, f, ":") != 3 || f[2] !~ /^[0-9]+$/ || f[3] !~ /^[0-9]+$/ || f[3] + 0 < 1) {
        bad = file ": " rest; next
      }
      if (f[1] == user || f[1] == uid) {
        if (tag == "U") { nu++; su = f[2] + 0; cu = f[3] + 0 } else { ng++; sg = f[2] + 0; cg = f[3] + 0 }
      } else {
        no++; os[no] = f[2] + 0; oe[no] = f[2] + f[3] - 1; oo[no] = f[1]; of[no] = file
      }
    }
    END {
      if (bad != "") { print "refuse cannot read this line of " bad; exit }
      if (nu + ng > 0) {
        if (nu != 1 || ng != 1) {
          printf "refuse %s has %d ranges in /etc/subuid and %d in /etc/subgid; the set-up needs exactly one of each\n", user, nu, ng; exit
        }
        if (cu != count || cg != count) {
          printf "refuse %s already has subordinate ranges of another size (%.0f and %.0f ids, not %.0f)\n", user, cu, cg, count; exit
        }
        if (su != sg) {
          printf "refuse %s has subordinate user ids from %.0f and group ids from %.0f; the set-up needs the same range for both\n", user, su, sg; exit
        }
        why = clash(su)
        if (why != "") { printf "refuse the subordinate range %.0f-%.0f of %s overlaps %s\n", su, su + count - 1, user, why; exit }
        printf "keep %.0f\n", su; exit
      }
      for (s = floor; s + count - 1 <= 4294967294; s += count)
        if (clash(s) == "") { printf "new %.0f\n", s; exit }
      printf "refuse there is no free range of %.0f ids above %.0f\n", count, floor
    }'
}

subid_file() {
  if [ -e "$1" ]; then printf '%s\n' "$1"; else printf '/dev/null\n'; fi
}

user_db_ids() {
  getent passwd | cut -d: -f3
  getent group | cut -d: -f3
}

# Step 2 (C70, C105): 65,536 subordinate user and group ids, so that each
# space and each build has an id of its own (U1, I1).
step_subids() {
  local uid answer start
  uid=$(runtime_uid)
  answer=$(choose_subids "$(subid_file /etc/subuid)" "$(subid_file /etc/subgid)" <(user_db_ids) "$uid")
  case $answer in
    'keep '*) start=${answer#keep } ;;
    'new '*)
      start=${answer#new }
      case $start in '' | *[!0-9]*) die "could not choose a subordinate range: $answer" ;; esac
      usermod --add-subuids "$start-$((start + SUBID_COUNT - 1))" \
        --add-subgids "$start-$((start + SUBID_COUNT - 1))" -- "$RUNTIME_USER"
      ;;
    'refuse '*) die "${answer#refuse }" ;;
    *) die "could not choose a subordinate range: $answer" ;;
  esac
  answer=$(choose_subids "$(subid_file /etc/subuid)" "$(subid_file /etc/subgid)" <(user_db_ids) "$uid")
  [ "$answer" = "keep $start" ] ||
    die "/etc/subuid and /etc/subgid do not hold the range $start for $RUNTIME_USER after usermod: $answer"
  say "step 2: the subordinate ids $start-$((start + SUBID_COUNT - 1)) of $RUNTIME_USER"
}

# Step 4 (C70): the controllers the runtime user's containers are limited
# by, delegated to its manager; and no manager without the runtime root's
# tmpfs (C115(2), E3): if it does not mount at boot, neither the API nor
# any container starts, and nothing writes to the host's /run.
step_delegate() {
  local dir
  dir=$(dropin_dir)
  make_dir "$dir" 0755
  write_file "$dir/openseat.conf" 0644 <<EOF
$SETUP_MARK
# Not without the runtime root's tmpfs (C115(2)).
[Unit]
RequiresMountsFor=$RUN_ROOT

# The controllers the containers of the runtime user are limited by (C70).
[Service]
Delegate=cpu memory pids
EOF
  DELEGATE_CHANGED=$CHANGED
  say "step 4: the controllers cpu, memory and pids delegated to user@$(runtime_uid).service"
}

check_tree() {
  local got
  got=$(stat -c '%F %U %G %a' -- "$1") || die "$1 was not made"
  [ "$got" = "directory $2 $3 $4" ] || die "$1 is a $got, not a directory $2:$3 with mode $4"
}

wait_for_socket() {
  local i
  for _ in $(seq 1 60); do
    [ -S "$1" ] && return 0
    sleep 1
  done
  return 1
}

# The controllers, and swap accounting, as the runtime user's manager has
# them. Podman warns that it drops a limit without them; the Hub refuses
# a container it warns about.
check_controllers() {
  local cg="/sys/fs/cgroup/user.slice/user-$1.slice/user@$1.service" c
  for c in cpu memory pids; do
    grep -qw -- "$c" "$cg/cgroup.controllers" 2>/dev/null || {
      [ "$DELEGATE_CHANGED" = 1 ] &&
        die "the controller $c is not delegated yet. Restart user@$1.service (every container of $RUNTIME_USER stops), then run this script again"
      die "the controller $c is not delegated to user@$1.service ($cg/cgroup.controllers)"
    }
  done
  [ -e "$cg/memory.swap.max" ] ||
    die "this host does not account swap for control groups (no memory.swap.max); Podman would run containers without their swap limit. Remove swapaccount=0 from the kernel's command line"
}

# Step 3 (C70): lingering, so that the runtime user has a manager, and so
# a control group of its own, without a login (U2).
step_linger() {
  local uid
  uid=$(runtime_uid)
  loginctl enable-linger -- "$RUNTIME_USER"
  systemctl start "user@$uid.service"
  wait_for_socket "/run/user/$uid/bus" || die "the manager of $RUNTIME_USER did not start (no /run/user/$uid/bus)"
  check_controllers "$uid"
  say "step 3: lingering for $RUNTIME_USER; its manager runs with cpu, memory and pids"
}

# Step 8 (U0): the manager's environment holds no XDG_RUNTIME_DIR or
# DBUS_SESSION_BUS_ADDRESS of another user, which breaks Podman's service.
step_environment() {
  local uid env name value expected file
  uid=$(runtime_uid)
  env=$(user_manager show-environment)
  for name in XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS; do
    case $name in
      XDG_RUNTIME_DIR) expected=/run/user/$uid ;;
      *) expected=unix:path=/run/user/$uid/bus ;;
    esac
    value=$(printf '%s\n' "$env" | sed -n "s/^$name=//p" | head -n 1)
    if [ -n "$value" ] && [ "$value" != "$expected" ]; then
      user_manager unset-environment "$name"
      say "WARNING: the manager of $RUNTIME_USER had $name=$value, which is not its own; it is cleared"
      for file in /etc/environment /etc/security/pam_env.conf; do
        if [ -f "$file" ] && grep -q "^[[:space:]]*$name" -- "$file"; then
          say "WARNING: $file sets $name; remove it there, or the manager takes it again when it starts"
        fi
      done
    fi
  done
  say "step 8: the environment of the manager of $RUNTIME_USER is its own"
}

# write_runtime_file DIR NAME: standard input into $RUNTIME_HOME/DIR/NAME,
# written as the runtime user. A file there that the set-up did not write
# is refused, not replaced.
write_runtime_file() {
  as_runtime /bin/sh -c '
    set -eu
    umask 077
    mkdir -p -- "$1"
    if [ -e "$1/$2" ] || [ -L "$1/$2" ]; then
      if [ -L "$1/$2" ] || [ ! -f "$1/$2" ] || [ "$(head -n 1 -- "$1/$2")" != "$3" ]; then
        echo "$1/$2 exists and was not written by the set-up; move it away, then run the set-up again" >&2
        exit 3
      fi
    fi
    cat >"$1/$2.openseat-new"
    mv -f -- "$1/$2.openseat-new" "$1/$2"
  ' sh "$RUNTIME_HOME/$1" "$2" "$SETUP_MARK" || die "could not write $RUNTIME_HOME/$1/$2 as $RUNTIME_USER"
}

# Step 9 (C112, C113, C115(4)): the one configuration file Podman reads,
# root's, and a drop-in for the runtime user's podman.service that names
# it in CONTAINERS_CONF and starts the service with an empty mounts file.
# With CONTAINERS_CONF set, Podman reads no other system or user
# containers.conf (containers.conf(5)). The file empties the hook
# directories, switches the proxy variables off, keeps the one value of
# the distribution's own file, and gives every container an annotation
# that 4.3-F reads back. This guards against configuration from the host,
# its packages, the operator or an accident; not against the runtime user
# itself, which owns every container already (docs/podman.md).
step_containers_conf() {
  write_file "$CONTAINERS_CONF" 0644 <<EOF
$SETUP_MARK
# The only containers.conf Podman reads for the Hub (CONTAINERS_CONF).
# Add nothing here: what is set here applies to every container of the
# Hub (docs/podman.md).
[containers]
# Read back by the Hub from a probe container: this file was read.
annotations = ["$CONF_CANARY_KEY=$CONF_CANARY_VALUE"]
# No base file for /etc/hosts: nothing of the host's /etc/hosts is copied
# into a container.
base_hosts_file = "none"
# The value of /usr/share/containers/containers.conf of Ubuntu 24.04.
default_sysctls = [
  "net.ipv4.ping_group_range=0 0",
]
# No proxy variable of the service's environment reaches a container.
http_proxy = false

[engine]
# No OCI hook of the host: rootless Podman runs none when this is empty.
hooks_dir = []
EOF
  CONF_CHANGED=$CHANGED
  write_file "$MOUNTS_FILE" 0644 </dev/null
  [ "$CHANGED" = 0 ] || CONF_CHANGED=1
  write_runtime_file .config/systemd/user/podman.service.d openseat.conf <<EOF
$SETUP_MARK
# Podman reads $CONTAINERS_CONF and no other containers.conf, and adds no
# mount of a mounts.conf (C113, C115(4)).
[Service]
Environment=CONTAINERS_CONF=$CONTAINERS_CONF
ExecStart=
ExecStart=$PODMAN_SERVICE
EOF
  user_manager daemon-reload
  check_containers_conf
  say "step 9: Podman reads $CONTAINERS_CONF alone, with the mounts file $MOUNTS_FILE"
}

# root_file PATH: PATH is a plain file of root's, mode 0644, in a
# directory only root can write.
root_file() {
  local got dir mode
  [ -f "$1" ] && ! [ -L "$1" ] || die "$1 is not a plain file"
  got=$(stat -c '%U %G %a' -- "$1")
  [ "$got" = "root root 644" ] || die "$1 is $got, not root root 644: only root may change it"
  dir=$(dirname "$1")
  got=$(stat -c '%U %a' -- "$dir")
  mode=${got#* }
  case $mode in '' | *[!0-7]*) die "cannot read the mode of $dir: $got" ;; esac
  [ "${got%% *}" = root ] && [ $((8#$mode & 8#022)) = 0 ] ||
    die "$dir is $got: it must be root's and writable by root alone"
}

# The check of C113 and C115(4): the two files are root's and nobody else
# can change them; podman.service sets CONTAINERS_CONF to the file and
# nothing else of its own, starts Podman as the set-up wrote it, and
# reads no environment file; the manager's environment holds no variable
# of Podman's configuration. `systemctl show` prints a unit's variables
# separated by spaces: each one is read as a whole, and anything that
# cannot be read so is refused.
check_containers_conf() {
  local env tokens token conf=0 files exec
  root_file "$CONTAINERS_CONF"
  root_file "$MOUNTS_FILE"
  ! [ -s "$MOUNTS_FILE" ] || die "$MOUNTS_FILE is not empty: every line of it would be a mount in every container"
  env=$(user_manager show --property=Environment --value podman.service)
  case $env in
    *[\"\'\\]*) die "podman.service of $RUNTIME_USER sets variables that cannot be read unambiguously: $env" ;;
  esac
  read -r -a tokens <<<"$env"
  for token in ${tokens[@]+"${tokens[@]}"}; do
    case $token in
      "CONTAINERS_CONF=$CONTAINERS_CONF") conf=$((conf + 1)) ;;
      # The package's; the set-up's ExecStart does not use it.
      LOGGING=*) ;;
      *) die "podman.service of $RUNTIME_USER sets ${token%%=*}; the set-up allows CONTAINERS_CONF=$CONTAINERS_CONF alone: remove the drop-in that sets it (systemctl --user -M $RUNTIME_USER@ cat podman.service)" ;;
    esac
  done
  [ "$conf" = 1 ] ||
    die "podman.service of $RUNTIME_USER sets CONTAINERS_CONF=$CONTAINERS_CONF $conf times, not once"
  if user_manager show-environment | grep -q '^CONTAINERS_'; then
    die "the manager of $RUNTIME_USER has a CONTAINERS_ variable in its environment, which changes what Podman reads; remove it (systemctl --user -M $RUNTIME_USER@ unset-environment NAME) and where it is set"
  fi
  files=$(user_manager show --property=EnvironmentFiles --value podman.service)
  [ -z "$files" ] ||
    die "podman.service of $RUNTIME_USER reads an environment file ($files), which may set CONTAINERS_CONF; remove that drop-in"
  exec=$(user_manager show --property=ExecStart --value podman.service)
  [ "$(printf '%s\n' "$exec" | grep -o 'path=' | wc -l)" = 1 ] &&
    case $exec in *"argv[]=$PODMAN_SERVICE ;"*) true ;; *) false ;; esac ||
    die "podman.service of $RUNTIME_USER does not start $PODMAN_SERVICE alone; it shows: $exec"
}

# The API service that runs, if one does, was started as step 9 says,
# with its file as it is now; one started otherwise is stopped. Stopping
# the API service stops no container (O4), and the socket starts it
# again.
check_running_service() {
  local pid envs argv
  pid=$(user_manager show --property=MainPID --value podman.service)
  case $pid in '' | 0) return 0 ;; *[!0-9]*) die "cannot read the process of podman.service: $pid" ;; esac
  envs=$(tr '\0' '\n' <"/proc/$pid/environ" | grep '^CONTAINERS_' || true)
  argv=$(tr '\0' ' ' <"/proc/$pid/cmdline")
  if [ "$CONF_CHANGED" = 1 ] || [ "$envs" != "CONTAINERS_CONF=$CONTAINERS_CONF" ] ||
    [ "$argv" != "$PODMAN_SERVICE " ]; then
    user_manager stop podman.service
    say "stopped podman.service of $RUNTIME_USER, which ran without the configuration of step 9 as it is now"
  fi
}

# Step 6 (C70, A7, A8): the runtime's API socket where the Hub connects:
# mode 0666, in a directory that keeps every other user out (step 7).
step_socket() {
  local got
  write_runtime_file .config/systemd/user/podman.socket.d openseat.conf <<EOF
$SETUP_MARK
# The socket of the runtime's API, where the Hub connects (C70).
[Socket]
ListenStream=
ListenStream=$SOCKET
SocketMode=0666
EOF
  user_manager daemon-reload
  user_manager enable podman.socket
  if ! [ -S "$SOCKET" ] || ! user_manager is-active --quiet podman.socket; then
    # Stopping the API service stops no container (O4).
    user_manager stop podman.service
    user_manager restart podman.socket
  fi
  wait_for_socket "$SOCKET" || die "the socket $SOCKET did not appear"
  check_running_service
  got=$(stat -c '%U %a' -- "$SOCKET")
  [ "$got" = "$RUNTIME_USER 666" ] || die "the socket $SOCKET is $got, not $RUNTIME_USER with mode 666"
  say "step 6: the runtime's API at $SOCKET"
}

# Step 10 (C83): the set-up's version. A Hub establishes its protections
# again when it changes.
step_record() {
  write_file "$SETUP_FILE" 0644 <<EOF
$SETUP_VERSION
EOF
  say "step 10: the set-up's version $SETUP_VERSION in $SETUP_FILE"
}
"#;

const SETUP_MAIN: &str = r#"
main() {
  need_root
  check_host
  check_run_root
  check_volumes_dir
  step_user
  step_jobs
  step_subids
  step_delegate
  step_network
  step_run_root
  step_trees
  step_linger
  step_environment
  step_containers_conf
  step_socket
  step_volumes
  step_record
  say "done. Now add the podman backend to the Hub's configuration and run openseat-hub check."
}

main "$@"
"#;

/// The set-up (§2): every step of C70, C88, C89, C92 and C105, for this
/// host's addresses of the moment, and since version 2 the directory of
/// the volumes (GX-27).
pub fn setup_script(
    s: &Settings,
    helper_uids: (u32, u32),
    addresses: &[IpAddr],
) -> Result<String, String> {
    s.check()?;
    check_helper_range(helper_uids)?;
    let mut vars = common_vars(s);
    let groups = |id: fn(&(u32, u32)) -> u32| {
        s.helper_groups
            .as_ref()
            .map_or_else(String::new, |range| id(range).to_string())
    };
    let own = |at: usize| {
        s.volumes
            .as_ref()
            .map_or_else(|_| String::new(), |v| v.hub[at].display().to_string())
    };
    vars.extend([
        ("VOLUMES_NONE", s.volumes.clone().err().unwrap_or_default()),
        ("VOLUMES_NOT_DATA", own(0)),
        ("VOLUMES_NOT_KEYS", own(1)),
        ("GROUPS_FIRST", groups(|r| r.0)),
        ("GROUPS_LAST", groups(|r| r.1)),
        ("HELPER_FIRST", helper_uids.0.to_string()),
        ("HELPER_LAST", helper_uids.1.to_string()),
        ("SUBID_FLOOR", SUBID_FLOOR.to_string()),
        ("SUBID_COUNT", SUBID_COUNT.to_string()),
        ("RUN_ROOT_OPTIONS", run_root_options()),
        ("RUN_ROOT_QUOTA", run_root_quota()),
        ("RUN_ROOT_QUOTA_PROBE", RUN_ROOT_QUOTA_PROBE.to_owned()),
        ("CONF_CANARY_KEY", CONF_CANARY_KEY.to_owned()),
        ("CONF_CANARY_VALUE", CONF_CANARY_VALUE.to_owned()),
        ("PODMAN_SERVICE", podman_service()),
        (
            "ACCEPT_VERSION",
            s.accept_version.clone().unwrap_or_default(),
        ),
    ]);
    vars.extend(address_vars(addresses));
    let mut out = header(
        "The host set-up",
        "# It makes the user that runs Podman, its subordinate ids, its manager\n\
         # and the drop-ins of that manager and its slice, the kind's runtime\n\
         # root and directories, Podman's configuration, the runtime's API\n\
         # socket and the directory of its volumes. It changes nothing the\n\
         # package installed. Over an older set-up, or run twice, it changes\n\
         # only what is not yet so: containers that run go on.\n\
         # The undo: openseat-hub containers setup --print --undo\n",
        &vars,
    );
    out.push_str(COMMON);
    out.push_str(WRITING);
    out.push_str(SETUP_STEPS);
    out.push_str(&trees_step(s));
    out.push_str(SETUP_MAIN);
    Ok(out)
}

/// How the runtime user's `podman.service` starts Podman (C115(4)): the
/// package's command, with its log level written out (the drop-in ignores
/// the package's `LOGGING`) and the set-up's empty mounts file.
fn podman_service() -> String {
    format!("/usr/bin/podman --log-level=info --default-mounts-file={MOUNTS_FILE} system service")
}

/// Step 7: the set-up's own `tmpfiles.d` file, with exactly the lines of
/// `TREE_MODES` (the socket's directory as configured), made at once and
/// at every boot; then each directory checked.
fn trees_step(s: &Settings) -> String {
    let mut lines = String::new();
    let mut checks = String::new();
    for (i, (path, owner, group, mode)) in TREE_MODES.iter().enumerate() {
        // The first entry is the socket's directory.
        let path = if i == 0 {
            s.socket_dir().display().to_string()
        } else {
            (*path).to_owned()
        };
        let user = owner.user(&s.runtime_user);
        let group = group.group();
        lines.push_str(&format!("d {path} {mode:04o} {user} {group} -\n"));
        checks.push_str(&format!(
            "  check_tree {} {} {} {}\n",
            quote(&path),
            quote(user),
            quote(group),
            quote(&format!("{mode:o}"))
        ));
    }
    debug_assert_eq!(TREE_MODES[0].1, Party::Runtime);
    format!(
        "\n# Step 7 (C70, C88, C89): the kind's directories and the socket's,\n\
         # from a tmpfiles.d file of the set-up's own, at once and at every\n\
         # boot. No path of the package is in it.\n\
         step_trees() {{\n  check_socket_dir\n  write_file \"$TMPFILES_FILE\" 0644 <<'EOF'\n{SETUP_MARK}\n\
         # Type Path Mode User Group Age\n{lines}EOF\n\
         \x20 systemd-tmpfiles --create -- \"$TMPFILES_FILE\"\n{checks}\
         \x20 say \"step 7: the kind's directories, from $TMPFILES_FILE\"\n}}\n"
    )
}

const UNDO_STEPS: &str = r#"
# remove_file PATH, remove_tree PATH, remove_empty_dir PATH.
remove_file() {
  if [ -e "$1" ] || [ -L "$1" ]; then
    rm -f -- "$1"
    say "removed $1"
  fi
}

remove_tree() {
  case $1 in
    "$DATA_ROOT" | "$RUN_ROOT") ;;
    /run/openseat-helper | /run/openseat-pam | /run/openseat-netns) die "will not remove $1: it is a directory of the package" ;;
    /run/openseat-*/*) die "will not remove $1: it is not a directory of the set-up" ;;
    /run/openseat-?*) ;;
    *) die "will not remove $1: it is not a directory of the set-up" ;;
  esac
  if [ -e "$1" ] || [ -L "$1" ]; then
    # A mount point inside is not crossed, and the removal then fails.
    rm -rf --one-file-system -- "$1"
    say "removed $1 and everything in it"
  fi
}

remove_empty_dir() {
  if [ -d "$1" ] && ! [ -L "$1" ]; then
    rmdir -- "$1" 2>/dev/null && say "removed $1" ||
      say "left $1: it holds files the set-up did not write"
  fi
}

# The socket's directory the set-up made, only when it is a directory of
# the runtime user (C115(3)).
remove_socket_dir() {
  local got
  [ -e "$1" ] || [ -L "$1" ] || return 0
  got=$(stat -c '%F %U' -- "$1")
  if [ "$got" = "directory $RUNTIME_USER" ]; then
    remove_tree "$1"
  else
    say "left $1: it is a $got, not a directory of $RUNTIME_USER"
  fi
}

# remove_runtime_file DIR NAME: $RUNTIME_HOME/DIR/NAME, as the runtime
# user, when it is the set-up's; then DIR when it is empty.
remove_runtime_file() {
  as_runtime /bin/sh -c '
    set -eu
    if [ -f "$1/$2" ] && ! [ -L "$1/$2" ]; then
      if [ "$(head -n 1 -- "$1/$2")" = "$3" ]; then
        rm -f -- "$1/$2"
        echo "openseat podman set-up: removed $1/$2"
      else
        echo "openseat podman set-up: left $1/$2: the set-up did not write it"
      fi
    fi
    if [ -d "$1" ] && ! [ -L "$1" ]; then rmdir -- "$1" 2>/dev/null || true; fi
  ' sh "$RUNTIME_HOME/$1" "$2" "$SETUP_MARK" </dev/null || die "could not remove $RUNTIME_HOME/$1/$2 as $RUNTIME_USER"
}

# remove_runtime_link DIR NAME: the link `enable` made, as the runtime
# user, when it leads to podman.socket; then DIR when it is empty. With
# it gone, lingering turned on again later does not start the socket.
remove_runtime_link() {
  as_runtime /bin/sh -c '
    set -eu
    if [ -L "$1/$2" ]; then
      case $(readlink -- "$1/$2") in
        */podman.socket) rm -f -- "$1/$2"; echo "openseat podman set-up: removed $1/$2" ;;
        *) echo "openseat podman set-up: left $1/$2: it does not lead to podman.socket" ;;
      esac
    fi
    if [ -d "$1" ] && ! [ -L "$1" ]; then rmdir -- "$1" 2>/dev/null || true; fi
  ' sh "$RUNTIME_HOME/$1" "$2" </dev/null || die "could not remove $RUNTIME_HOME/$1/$2 as $RUNTIME_USER"
}

# The Hub's containers: those with its label.
remove_containers() {
  local ids id
  ids=$(as_runtime /usr/bin/podman ps --all --quiet --no-trunc --filter label=openseat.hub </dev/null) ||
    die "Podman did not list the containers of the Hub. If it says to run podman system migrate, run the command that openseat-hub containers recover --print prints, then this script again"
  for id in $ids; do
    case $id in *[!0-9a-f]*) die "Podman listed something that is not a container id: $id" ;; esac
  done
  if [ -n "$ids" ]; then
    # shellcheck disable=SC2086
    as_runtime /usr/bin/podman rm --force -- $ids </dev/null >/dev/null
    say "removed the containers of the Hub"
  fi
}

# stop_runtime_user UID: every process of that user id ended before its
# trees and its rules go: its manager, its sessions, and anything else
# that runs as it (containers without the label, conmon, a FUSE server).
stop_runtime_user() {
  local procs=
  systemctl stop "user@$1.service"
  loginctl terminate-user -- "$1" 2>/dev/null || true
  for _ in $(seq 1 30); do
    procs=$(pgrep -u "$1" | tr '\n' ' ' || true)
    [ -n "$procs" ] || { say "no process of the user id $1 runs"; return 0; }
    sleep 1
  done
  die "processes of the user id $1 still run ($procs); end them (loginctl terminate-user $1, or kill them), then run this script again"
}

# The user ids whose manager or slice has a drop-in of the set-up's.
marked_dropin_ids() {
  local base file dir id
  base=$(systemd_dir)
  for file in "$base"/user@*.service.d/openseat.conf "$base"/user@*.service.d/openseat-network.conf \
    "$base"/user-*.slice.d/openseat-network.conf; do
    if ! [ -f "$file" ] || [ -L "$file" ]; then continue; fi
    [ "$(head -n 1 -- "$file")" = "$SETUP_MARK" ] || continue
    dir=${file%/*}
    id=${dir##*/}
    id=${id#user@}
    id=${id#user-}
    id=${id%.service.d}
    id=${id%.slice.d}
    case $id in '' | *[!0-9]*) continue ;; esac
    printf '%s\n' "$id"
  done | sort -u
}

# deny_remove FILE: the two lines deny_add wrote, and no other.
deny_remove() {
  local new="$1.openseat-new"
  if ! [ -f "$1" ] || [ -L "$1" ]; then return 0; fi
  grep -qxF -- "$DENY_MARK" "$1" || return 0
  rm -f -- "$new"
  cp -p -- "$1" "$new"
  awk -v mark="$DENY_MARK" -v user="$RUNTIME_USER" '
    skip { skip = 0; if ($0 == user) next }
    $0 == mark { skip = 1; next }
    { print }' "$1" >"$new"
  mv -f -- "$new" "$1"
  say "removed $RUNTIME_USER from $1"
}

# deny_undo FILE: the set-up's lines out of FILE; FILE itself when the
# set-up made it (its state says so) and nothing else is in it now (E5).
deny_undo() {
  deny_remove "$1"
  if state_has "created $1" && [ -f "$1" ] && ! [ -L "$1" ]; then
    if grep -q '[^[:space:]]' -- "$1"; then
      say "left $1: the set-up made it, and it now holds lines of others"
    else
      remove_file "$1"
    fi
  fi
}

# The set-up's drop-ins for any user id, found by their first line (E8):
# they go even when the user is gone, or the configuration names another.
remove_marked_dropins() {
  local base file dir id dirs=()
  base=$(systemd_dir)
  for file in "$base"/user@*.service.d/openseat.conf "$base"/user@*.service.d/openseat-network.conf \
    "$base"/user-*.slice.d/openseat-network.conf; do
    if ! [ -f "$file" ] || [ -L "$file" ]; then continue; fi
    dir=${file%/*}
    id=${dir##*/}
    id=${id#user@}
    id=${id#user-}
    id=${id%.service.d}
    id=${id%.slice.d}
    case $id in '' | *[!0-9]*) continue ;; esac
    if [ "$(head -n 1 -- "$file")" = "$SETUP_MARK" ]; then
      remove_file "$file"
    else
      say "left $file: the set-up did not write it"
    fi
    case " ${dirs[*]-} " in *" $dir "*) ;; *) dirs+=("$dir") ;; esac
  done
  for dir in ${dirs[@]+"${dirs[@]}"}; do remove_empty_dir "$dir"; done
}

# The directory of the backend's volumes, only while it is empty: what is
# in it is the galaxies', and goes with no set-up.
remove_volumes_dir() {
  [ -n "$VOLUMES_DIR" ] || return 0
  (
    enter_volumes || exit 0
    if ! [ -d "./$VOLUMES_BACKEND" ] || [ -L "./$VOLUMES_BACKEND" ]; then exit 0; fi
    if rmdir -- "./$VOLUMES_BACKEND" 2>/dev/null; then
      say "removed $VOLUMES_DIR/podman/$VOLUMES_BACKEND"
    else
      say "left $VOLUMES_DIR/podman/$VOLUMES_BACKEND: it holds the volumes of galaxies, of ids of $RUNTIME_USER. Copy what is needed, then remove it (rm -rf --one-file-system $VOLUMES_DIR/podman/$VOLUMES_BACKEND) before you remove that user"
    fi
  )
  if ! [ -L "$VOLUMES_DIR/podman" ]; then rmdir -- "$VOLUMES_DIR/podman" 2>/dev/null || true; fi
}

# The runtime root unmounted, and its unit off, before the tree goes.
unmount_run_root() {
  if systemctl cat -- "$RUN_ROOT_UNIT" >/dev/null 2>&1; then
    systemctl disable --now -- "$RUN_ROOT_UNIT" || die "could not stop $RUN_ROOT_UNIT"
  fi
  if mountpoint -q -- "$RUN_ROOT"; then
    die "$RUN_ROOT is still a mount point; unmount it (umount $RUN_ROOT), then run this script again"
  fi
}

main() {
  local uid ranges socket_dir id
  need_root
  uid=$(runtime_uid)
  # Before its tmpfiles file goes: the directory this set-up made.
  socket_dir=$(installed_socket_dir)
  if [ -n "$uid" ]; then
    if systemctl is-active --quiet "user@$uid.service"; then
      remove_containers
      user_manager stop podman.socket podman.service
      user_manager disable podman.socket
      say "stopped the runtime's API service"
    else
      say "the manager of $RUNTIME_USER does not run: no container of it runs"
    fi
    loginctl disable-linger -- "$RUNTIME_USER"
    say "lingering is off for $RUNTIME_USER"
    stop_runtime_user "$uid"
    remove_runtime_link .config/systemd/user/sockets.target.wants podman.socket
    remove_runtime_file .config/systemd/user/podman.socket.d openseat.conf
    remove_runtime_file .config/systemd/user/podman.service.d openseat.conf
  else
    say "there is no user $RUNTIME_USER"
  fi
  # F6: a manager whose rules go stops first, also when its user is gone
  # (userdel -f leaves a lingering manager and its containers running).
  for id in $(marked_dropin_ids); do
    [ "$id" = "$uid" ] || stop_runtime_user "$id"
  done
  deny_undo /etc/cron.deny
  deny_undo /etc/at.deny
  unmount_run_root
  remove_volumes_dir
  remove_tree "$DATA_ROOT"
  remove_tree "$RUN_ROOT"
  if [ -n "$socket_dir" ]; then
    remove_socket_dir "$socket_dir"
  else
    say "no socket directory of the set-up is recorded in $TMPFILES_FILE"
  fi
  remove_file "$TMPFILES_FILE"
  remove_file "/etc/systemd/system/$RUN_ROOT_UNIT"
  remove_marked_dropins
  remove_file "$CONTAINERS_CONF"
  remove_file "$MOUNTS_FILE"
  remove_file "$SETUP_FILE"
  remove_file "$SETUP_STATE"
  systemctl daemon-reload
  if [ -n "$uid" ]; then
    ranges=$(awk -F: -v u="$RUNTIME_USER" -v i="$uid" '$1 == u || $1 == i { printf "%s %s-%.0f; ", FILENAME, $2, $2 + $3 - 1 }' \
      "$(subid_file /etc/subuid)" "$(subid_file /etc/subgid)")
    say "left for you: the user $RUNTIME_USER (id $uid), the group $RUNTIME_GROUP, the home $RUNTIME_HOME with Podman's storage, and the subordinate ids (${ranges:-none}). Files may still be owned by them. To remove them: userdel --remove $RUNTIME_USER, then groupdel $RUNTIME_GROUP if it is left, then check /etc/subuid and /etc/subgid. Remove the home with the user: a new set-up refuses an old one"
  fi
  say "done"
}

subid_file() {
  if [ -e "$1" ]; then printf '%s\n' "$1"; else printf '/dev/null\n'; fi
}

main "$@"
"#;

/// The undo (C88): the Hub's containers removed, the API service stopped,
/// lingering off, the trees, the socket directory, the `tmpfiles.d` file,
/// the drop-ins, the runtime user's two files and the record removed. The
/// user, its group, home and subordinate ids are left and named.
pub fn undo_script(s: &Settings) -> Result<String, String> {
    s.check()?;
    let mut out = header(
        "The undo of the host set-up",
        "# It removes what the set-up made, and the Hub's containers. It leaves\n\
         # the runtime user, its group, its home and its subordinate ids, and\n\
         # says how to remove them: files may still be owned by them. It\n\
         # leaves the volumes of galaxies too, and names their directory.\n",
        &common_vars(s),
    );
    out.push_str(COMMON);
    out.push_str(UNDO_STEPS);
    Ok(out)
}

/// The address rules alone (C92), for the host's addresses of the moment.
pub fn network_rules_script(s: &Settings, addresses: &[IpAddr]) -> Result<String, String> {
    s.check()?;
    let mut vars = common_vars(s);
    vars.extend(address_vars(addresses));
    let mut out = header(
        "The address rules of the host set-up",
        "# Step 5 of the set-up alone: run it when an address of this host was\n\
         # added or changed. Containers that run keep running.\n",
        &vars,
    );
    out.push_str(COMMON);
    out.push_str(WRITING);
    out.push_str(
        r#"
main() {
  need_root
  [ -n "$(runtime_uid)" ] || die "there is no user $RUNTIME_USER: run the set-up first"
  step_network
}

main "$@"
"#,
    );
    Ok(out)
}

/// What root runs after the runtime user's manager restarted and Podman
/// asks for `system migrate` (C98): as the runtime user, under the
/// service manager, with the API service's configuration (E13). Standard
/// input is `/dev/null` and both outputs go through a pipe that passes
/// printable text alone, so that no process of the runtime user holds a
/// descriptor of root's terminal, or writes escape sequences to it. The
/// unit reaches no address and ends after [`RUNTIME_MAX_SEC`] (F5).
pub fn recover_script(runtime_user: &str, uid: u32) -> Result<String, String> {
    openseat_types::podman::check_runtime_user(runtime_user)?;
    if uid == 0 {
        return Err(format!(
            "{runtime_user} has the user id 0; it cannot be the runtime user"
        ));
    }
    Ok(format!(
        "systemd-run --quiet --wait --pipe --collect --uid={runtime_user} \
         -p IPAddressDeny=any -p RuntimeMaxSec={RUNTIME_MAX_SEC} \
         -p Environment=XDG_RUNTIME_DIR=/run/user/{uid} \
         -p Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{uid}/bus \
         -p Environment=CONTAINERS_CONF={CONTAINERS_CONF} -p WorkingDirectory=/ \
         /usr/bin/podman --default-mounts-file={MOUNTS_FILE} system migrate </dev/null 2>&1 \
         | tr -cd '[:print:]\\n'\n"
    ))
}

// ---------------------------------------------------------------------------
// The host.

// ---------------------------------------------------------------------------
// The commands.

/// Which script `containers setup --print` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    Setup,
    Undo,
    NetworkRules,
}

/// What `containers setup` says without `--print`.
pub const NOT_RUN: &str = "openseat-hub does not change the host itself. Print the script with \
    `openseat-hub containers setup --print > podman-setup.sh`, read it, then run it as root \
    with `bash podman-setup.sh` (docs/podman.md)";

/// What `containers recover` says without `--print`.
pub const RECOVER_NOT_RUN: &str = "openseat-hub does not run Podman's repair itself. Print the \
    command with `openseat-hub containers recover --print`, read it, then run it as root \
    (docs/podman.md)";

/// Refuses a Hub whose own directories and the set-up's are inside one
/// another (C89). The printed scripts call it, and so does the kind's
/// check at start (4.3-F).
pub fn check_apart(s: &Settings, config: &HubConfig) -> Result<(), String> {
    let hub = [
        config.server.data_dir.as_path(),
        config.server.keys_dir.as_path(),
        Path::new(openseat_types::paths::DEFAULT_RUN_DIR),
    ];
    // As written, by the configuration's own rule (C125(3)), then as the
    // host resolves the paths.
    openseat_types::podman::check_apart_as_written(&hub, &s.socket)?;
    paths_apart(&hub, &openseat_types::podman::kind_dirs(&s.socket))
}

/// Reads the configuration file for the keys the scripts take
/// (`isolation.uid_range`, `server.data_dir`, `server.keys_dir`), without
/// the checks of a Hub that starts: the host can be set up before the rest
/// of the configuration is written. Those keys are checked here.
fn read_config(path: &Path) -> Result<HubConfig, String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "cannot read the configuration file {}: {e}. Give its path with `--config`.",
            path.display()
        )
    })?;
    toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// `openseat-hub containers setup --print [--undo | --network-rules]
/// [--backend <name>]`.
pub fn print_setup(
    config_path: &Path,
    script: Script,
    backend: Option<&str>,
) -> Result<String, String> {
    let config = read_config(config_path)?;
    let settings = Settings::of_entry(&config, backend)?;
    check_apart(&settings, &config)?;
    let [first, last] = config.isolation.uid_range;
    match script {
        Script::Setup => setup_script(&settings, (first, last), &host_addresses()?),
        Script::Undo => undo_script(&settings),
        Script::NetworkRules => network_rules_script(&settings, &host_addresses()?),
    }
}

/// `openseat-hub containers recover --print`: the runtime user from the
/// configuration, its id from the user database.
pub fn print_recover(config_path: &Path, backend: Option<&str>) -> Result<String, String> {
    let config = read_config(config_path)?;
    let settings = Settings::of_entry(&config, backend)?;
    let passwd = std::fs::read_to_string("/etc/passwd")
        .map_err(|e| format!("cannot read /etc/passwd: {e}"))?;
    let uid = uid_in_passwd(&passwd, &settings.runtime_user).ok_or_else(|| {
        format!(
            "there is no user {} in /etc/passwd; the set-up has not been run on this host",
            settings.runtime_user
        )
    })?;
    recover_script(&settings.runtime_user, uid)
}

/// `openseat-hub containers check-run-root` (hidden): the runtime root as
/// this host has it mounted, by [`check_run_root_mount`]. For the research
/// run, which records what the kernel shows (E10), and for an operator.
pub fn check_run_root_now() -> Result<String, String> {
    let mountinfo = std::fs::read("/proc/self/mountinfo")
        .map_err(|e| format!("cannot read /proc/self/mountinfo: {e}"))?;
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .map_err(|e| format!("cannot read /proc/meminfo: {e}"))?;
    let mount = check_run_root_mount(&mountinfo, &meminfo, Path::new(RUN_ROOT))?;
    Ok(format!(
        "{RUN_ROOT}: a tmpfs of its own, {} bytes, {} inodes, {}\n",
        mount.size,
        mount.inodes,
        if mount.user_quota {
            "with user quotas"
        } else {
            "WITHOUT user quotas: one space can fill it for the others"
        }
    ))
}

#[cfg(test)]
mod tests;
