//! Keeps the project of a file out of an application's reach (GX-29).
//!
//! The hard quota of a volume counts the files of one project id, and a
//! new file takes the id of its directory by the directory's inherit flag.
//! Both belong to the file's owner: an application could give its files
//! another id and leave its quota, or charge another volume, also from a
//! space that mounts no volume, whose files lie on the same file system.
//! So every program a unit runs is refused the calls that change them.
//!
//! systemd's `SystemCallFilter` knows calls and not their arguments, and
//! `ioctl` as a whole cannot be refused. The helper's own program, the
//! first of every such unit, therefore installs this seccomp filter before
//! it does anything else. Every process of the unit inherits it, and none
//! can take it off: the kernel only ever adds filters, and no new
//! privileges are gained (`no_new_privs`, which the installation sets too).
//! No operation of io_uring makes these requests.
//!
//! Until the filter is there, the process must be out of reach of the other
//! processes of its user, which may be content already: see
//! [`out_of_reach`] and [`readable_by_others`].
//!
//! The filter also refuses `seccomp` itself. The unit allows that call for
//! this installation alone; after it, a program gets EPERM for it, as it
//! did when the unit did not allow it. `prctl(PR_SET_SECCOMP)` is as before.

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The requests of `ioctl` that change the project id or the flags of a
/// file. The same numbers on every architecture below.
const REQUESTS: [u32; 3] = [
    0x401c_5820, // FS_IOC_FSSETXATTR
    0x4008_6602, // FS_IOC_SETFLAGS
    0x4004_6602, // FS_IOC32_SETFLAGS
];

/// `file_setattr`, since Linux 6.17: the same change as a call of its own.
const FILE_SETATTR: i64 = 469;

/// The bit in the number of a call of the x32 interface, which the kernel
/// reports as x86_64.
const X32: i64 = 0x4000_0000;

/// The architecture, and the numbers on it of `ioctl` and of the calls that
/// are refused whatever their arguments are: `file_setattr` and `seccomp`.
type Calls = (TargetArch, &'static [i64], &'static [i64]);

fn architecture(name: &str) -> Result<Calls, String> {
    match name {
        "x86_64" => Ok((
            TargetArch::x86_64,
            &[16, X32 | 16, X32 | 514],
            &[FILE_SETATTR, X32 | FILE_SETATTR, 317, X32 | 317],
        )),
        "aarch64" => Ok((TargetArch::aarch64, &[29], &[FILE_SETATTR, 277])),
        _ => Err(format!(
            "this program knows no filter for the architecture `{name}` that keeps the project \
             of a file, so nothing is run; use a host with x86_64 or aarch64"
        )),
    }
}

/// The filter for the architecture `name`: EPERM for the calls above, and
/// every other call as before.
fn program(name: &str) -> Result<BpfProgram, String> {
    let (arch, ioctls, whole) = architecture(name)?;
    let build = || -> Result<BpfProgram, seccompiler::BackendError> {
        let mut requests = Vec::new();
        for request in REQUESTS {
            // The kernel takes 32 bits of the argument and ignores the
            // rest, so only they are compared.
            requests.push(SeccompRule::new(vec![SeccompCondition::new(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                request.into(),
            )?])?);
        }
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> =
            ioctls.iter().map(|nr| (*nr, requests.clone())).collect();
        // No rule: whatever the arguments are.
        rules.extend(whole.iter().map(|nr| (*nr, Vec::new())));
        SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(rustix::io::Errno::PERM.raw_os_error().unsigned_abs()),
            arch,
        )?
        .try_into()
    };
    build().map_err(|e| format!("the filter that keeps the project of a file is not valid: {e}"))
}

/// Puts the filter on this thread and all it starts from now on. Call it
/// before any other thread is started, and run nothing where it fails. In
/// a process that has the filter already, as when one program of this kind
/// runs another, it is not installed twice.
pub fn install() -> Result<(), String> {
    let program = program(std::env::consts::ARCH)?;
    match seccompiler::apply_filter(&program) {
        Ok(()) => Ok(()),
        Err(_) if is_installed() => Ok(()),
        Err(e) => Err(format!(
            "cannot install the filter that keeps the project of a file, so nothing is run; \
             the kernel must have seccomp filters: {e}"
        )),
    }
}

/// Whether a request the filter refuses is refused. A device has no flags,
/// so without the filter the kernel's answer is another than EPERM.
fn is_installed() -> bool {
    std::fs::File::open("/dev/null").is_ok_and(|file| {
        rustix::fs::ioctl_setflags(&file, rustix::fs::IFlags::empty())
            == Err(rustix::io::Errno::PERM)
    })
}

/// Keeps the other processes of this user out of this one: they can stop
/// it at any moment, and without this could write their own code into it
/// before it has its filter. The very first thing to do; between the start
/// of the program and this, only its mode keeps them out
/// ([`readable_by_others`]). A program this one runs is itself again.
pub fn out_of_reach() -> Result<(), String> {
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .map_err(|e| format!("cannot keep other processes out of this one, so nothing is run: {e}"))
}

/// Refuses a first program of the units that others than root may read, as
/// its owner always can.
/// The kernel protects a process from its user only when that user may not
/// read the program it runs.
pub fn readable_by_others(launcher: &Path) -> Result<(), String> {
    let shown = launcher.display();
    let meta = std::fs::metadata(launcher)
        .map_err(|e| format!("the mode of `{shown}` cannot be read: {e}"))?;
    if meta.uid() == 0 && meta.mode() & 0o044 == 0 {
        return Ok(());
    }
    Err(format!(
        "`{shown}` belongs to user {} and has mode {:04o}, so others than root may read it, and \
         a program of a space could take over a unit that is starting and leave its hard quota; \
         run `chown root:root {shown}` and `chmod 0711 {shown}`, or install the package again",
        meta.uid(),
        meta.mode() & 0o7777
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const ALLOW: u32 = 0x7fff_0000;
    const EPERM: u32 = 0x0005_0001;
    const KILL_PROCESS: u32 = 0x8000_0000;
    const AUDIT_X86_64: u32 = 0xc000_003e;
    const AUDIT_AARCH64: u32 = 0xc000_00b7;

    /// What the kernel answers to a call under `program`: the few
    /// instructions such filters are made of.
    fn answer(program: &BpfProgram, audit: u32, nr: i64, args: [u64; 6]) -> u32 {
        // struct seccomp_data, little endian on both architectures.
        let mut data = Vec::new();
        data.extend(u32::try_from(nr).unwrap().to_le_bytes());
        data.extend(audit.to_le_bytes());
        data.extend(0u64.to_le_bytes());
        for arg in args {
            data.extend(arg.to_le_bytes());
        }
        let (mut at, mut a) = (0, 0u32);
        loop {
            let step = &program[at];
            at += 1;
            let jump = |yes: bool| usize::from(if yes { step.jt } else { step.jf });
            match step.code {
                0x20 => {
                    let from = step.k as usize;
                    a = u32::from_le_bytes(data[from..from + 4].try_into().unwrap());
                }
                0x54 => a &= step.k,
                0x05 => at += step.k as usize,
                0x15 => at += jump(a == step.k),
                0x25 => at += jump(a > step.k),
                0x35 => at += jump(a >= step.k),
                0x06 => return step.k,
                other => panic!("instruction {other:#x}"),
            }
        }
    }

    #[test]
    fn the_calls_that_change_the_project_of_a_file_are_refused() {
        // The numbers of the calls, from the kernel's own tables.
        for (name, audit, ioctl, others) in [
            (
                "x86_64",
                AUDIT_X86_64,
                16,
                [0, 1, 157, 257, 316, 318, 468, 470],
            ),
            (
                "aarch64",
                AUDIT_AARCH64,
                29,
                [16, 63, 64, 167, 276, 278, 468, 470],
            ),
        ] {
            let program = program(name).unwrap();
            let ask = |nr, request| answer(&program, audit, nr, [3, request, 7, 0, 0, 0]);
            for request in [0x401c_5820, 0x4008_6602, 0x4004_6602] {
                assert_eq!(ask(ioctl, request), EPERM, "{name} {request:#x}");
                // The kernel does not see the upper half.
                let high = request | 0xffff_ffff_0000_0000;
                assert_eq!(ask(ioctl, high), EPERM, "{name} {high:#x}");
                // Another argument of the same value is none of this.
                let elsewhere = [request, 0x5401, request, request, 0, 0];
                assert_eq!(answer(&program, audit, ioctl, elsewhere), ALLOW);
            }
            // Reading them, a terminal, a socket, non-blocking files.
            for request in [0x801c_581f, 0x8008_6601, 0x5401, 0x5413, 0x541b, 0x5421, 0] {
                assert_eq!(ask(ioctl, request), ALLOW, "{name} {request:#x}");
            }
            assert_eq!(ask(469, 0), EPERM, "{name}");
            let seccomp = if name == "x86_64" { 317 } else { 277 };
            assert_eq!(ask(seccomp, 0), EPERM, "{name}");
            for nr in others {
                assert_eq!(ask(nr, 0x401c_5820), ALLOW, "{name} {nr}");
            }
            // A call that claims another architecture never passes.
            let other = answer(&program, 0x4000_0003, ioctl, [0; 6]);
            assert_eq!(other, KILL_PROCESS, "{name}");
        }
        // The x32 interface reaches the same calls under other numbers.
        let program = program("x86_64").unwrap();
        for nr in [16, 514] {
            let args = [3, 0x401c_5820, 7, 0, 0, 0];
            assert_eq!(
                answer(&program, AUDIT_X86_64, 0x4000_0000 | nr, args),
                EPERM
            );
        }
        for nr in [469, 317] {
            let nr = 0x4000_0000 | nr;
            assert_eq!(answer(&program, AUDIT_X86_64, nr, [0; 6]), EPERM, "{nr}");
        }
    }

    /// Without a filter nothing may run, so an architecture nobody wrote
    /// one for is an error, also one the library knows.
    #[test]
    fn an_architecture_without_a_filter_is_an_error() {
        for name in ["riscv64", "s390x", "x86", ""] {
            let why = program(name).unwrap_err();
            assert!(why.contains("nothing is run"), "{why}");
        }
        assert!(program(std::env::consts::ARCH).is_ok());
    }

    /// In the kernel: this thread and the programs it starts are refused,
    /// other calls of `ioctl` are not, and the filter cannot be taken off.
    #[test]
    fn the_kernel_refuses_under_the_filter() {
        use rustix::fs::{IFlags, ioctl_getflags, ioctl_setflags};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let file = std::fs::File::create(&path).unwrap();
        // Of its own, since the filter stays on it.
        std::thread::spawn(move || {
            let flags = ioctl_getflags(&file).unwrap_or(IFlags::empty());
            assert!(!is_installed());
            install().unwrap();
            assert!(is_installed());
            assert_eq!(
                ioctl_setflags(&file, flags).unwrap_err(),
                rustix::io::Errno::PERM
            );
            // Allowed as before: the file system answers, whatever it says.
            assert_ne!(ioctl_getflags(&file).err(), Some(rustix::io::Errno::PERM));
            assert!(rustix::io::ioctl_fionbio(&file, false).is_ok());
            // No other filter can be added by this call, not even this
            // one, and asking for it again is no error.
            let again = seccompiler::apply_filter(&program(std::env::consts::ARCH).unwrap());
            assert!(
                matches!(&again, Err(seccompiler::Error::Seccomp(e)) if e.raw_os_error() == Some(1)),
                "{again:?}"
            );
            install().unwrap();
            assert_eq!(
                ioctl_setflags(&file, flags).unwrap_err(),
                rustix::io::Errno::PERM
            );
            let status = std::process::Command::new("cat")
                .arg("/proc/self/status")
                .output()
                .unwrap();
            let status = String::from_utf8(status.stdout).unwrap();
            assert!(status.contains("NoNewPrivs:\t1"), "{status}");
            assert!(status.contains("Seccomp:\t2"), "{status}");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_program_others_may_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("program");
        assert!(readable_by_others(&program).is_err(), "it is not there");
        std::fs::write(&program, "").unwrap();
        for (mode, fine) in [
            (0o711, true),
            (0o755, false),
            (0o750, false),
            (0o715, false),
        ] {
            std::fs::set_permissions(&program, PermissionsExt::from_mode(mode)).unwrap();
            match readable_by_others(&program) {
                Ok(()) => assert!(fine, "{mode:o}"),
                Err(why) => {
                    assert!(!fine, "{mode:o}: {why}");
                    assert!(why.contains(&format!("mode {mode:04o}")), "{why}");
                    assert!(why.contains("chmod 0711"), "{why}");
                }
            }
        }
        // Its owner can always read it, or make it so.
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o711)).unwrap();
        std::os::unix::fs::chown(&program, Some(60001), Some(0)).unwrap();
        let why = readable_by_others(&program).unwrap_err();
        assert!(why.contains("belongs to user 60001"), "{why}");
        assert!(why.contains("chown root:root"), "{why}");
    }
}
