//! Runs only inside the emulated Linux machine, never on the build host.
mod program;
#[path = "../src/wire.rs"]
mod wire;
use std::{
    env, fs, io,
    os::unix::process::CommandExt,
    process::{Command, ExitCode},
};

unsafe extern "C" {
    fn chroot(path: *const std::ffi::c_char) -> i32;
    fn setgroups(len: usize, groups: *const u32) -> i32;
    fn setgid(gid: u32) -> i32;
    fn setuid(uid: u32) -> i32;
}

fn check(rc: i32) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn identity(user: &str) -> io::Result<(u32, u32, String)> {
    let (name, group) = user.split_once(':').unwrap_or((user, ""));
    let mut uid = if name.is_empty() || name == "root" {
        Some(0)
    } else {
        name.parse().ok()
    };
    let mut gid = 0;
    let mut home = String::from("/");
    if let Ok(accounts) = fs::read_to_string("/etc/passwd") {
        for line in accounts.lines() {
            if let [login, _, id, primary, _, dir, ..] =
                line.split(':').collect::<Vec<_>>().as_slice()
                && (*login == name || *id == name)
            {
                uid = id.parse().ok();
                gid = primary
                    .parse()
                    .map_err(|_| io::Error::other("invalid primary gid"))?;
                home = dir.to_string();
                break;
            }
        }
    }
    if !group.is_empty() {
        gid = match group.parse() {
            Ok(id) => id,
            Err(_) => fs::read_to_string("/etc/group")?
                .lines()
                .find_map(|line| {
                    let mut fields = line.split(':');
                    (fields.next()? == group)
                        .then(|| fields.nth(1)?.parse().ok())
                        .flatten()
                })
                .ok_or_else(|| io::Error::other("unknown group"))?,
        };
    }
    let uid = uid.ok_or_else(|| io::Error::other("unknown user"))?;
    if uid == u32::MAX || gid == u32::MAX {
        return Err(io::Error::other("invalid user or group"));
    }
    Ok((uid, gid, home))
}

fn run() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let missing = || io::Error::other("missing guest argument");
    let user = args.next().ok_or_else(missing)?;
    let dir = args.next().ok_or_else(missing)?;
    let count = args
        .next()
        .ok_or_else(missing)?
        .parse::<usize>()
        .map_err(|_| missing())?;
    let mut vars = Vec::new();
    for _ in 0..count {
        let pair = args.next().ok_or_else(missing)?;
        let (key, value) = pair.split_once('=').ok_or_else(missing)?;
        vars.push((key.to_string(), value.to_string()));
    }
    let program = args.next().ok_or_else(missing)?;
    // SAFETY: constant NUL-terminated path in the guest. No host paths
    // or credentials enter this process. Check every step before exec.
    check(unsafe { chroot(c"/mnt/image".as_ptr()) })?;
    env::set_current_dir("/")?;
    let (uid, gid, home) = identity(&user)?;
    // SAFETY: a zero group count permits a null pointer. The scalar IDs
    // refer to the guest and are applied before any image code can run.
    unsafe {
        check(setgroups(0, std::ptr::null()))?;
        check(setgid(gid))?;
        check(setuid(uid))?;
    }
    env::set_current_dir(if dir.is_empty() { "/" } else { &dir })?;
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("HOME", home)
        .envs(vars)
        .env("PWD", env::current_dir()?)
        .args(args);
    if let Some(term) = env::var_os("TERM")
        && !cmd.get_envs().any(|(k, _)| k == "TERM")
    {
        cmd.env("TERM", term);
    }
    Err(cmd.exec())
}

fn main() -> ExitCode {
    let name = env::args().next().unwrap_or_default();
    if name.rsplit('/').next() != Some("rust-linux-exec") {
        return program::run().unwrap_or_else(|e| {
            eprintln!("host program: {e}");
            ExitCode::from(125)
        });
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("guest exec: {e}");
            ExitCode::from(if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            })
        }
    }
}
