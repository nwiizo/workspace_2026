use rust_linux_native::{
    Command, Config, Error, Image, ImageStore, Machine, Mount, Result, Terminal,
};
use std::{
    env,
    fs::File,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::Duration,
};

const HELP: &str = "usage: rust-linux-native [--boot-log] [--] PROGRAM [ARG ...]
       rust-linux-native run [OPTIONS] IMAGE [ARG ...]
       rust-linux-native console [OPTIONS]
       rust-linux-native pull IMAGE...
       rust-linux-native save -o FILE IMAGE
       rust-linux-native images | rmi IMAGE... | version
       rust-linux-native dockerd -H unix:///path/to/docker.sock

IMAGE   registry reference, cached reference or ID, local archive or OCI directory
        Use - for the built-in BusyBox image.
OPTIONS -e KEY=VALUE  -w DIR  -u USER[:GROUP]  --entrypoint PROGRAM
        -i  -t  -p [IP:]HOSTPORT:PORT  -m MiB  --timeout SECONDS
        -v HOSTDIR:GUESTDIR[:ro|rw]  (default ro)
        --max-output BYTES  --aslr  --boot-log";

fn store() -> Result<ImageStore> {
    let path = env::var_os("RUST_LINUX_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache/rust-linux/images"))
        })
        .ok_or(Error::Configuration("set RUST_LINUX_CACHE or HOME"))?;
    Ok(ImageStore::new(path))
}

fn image(name: &str) -> Result<Image> {
    if Path::new(name).try_exists()? || name.starts_with(['.', '/']) {
        return Image::load(name);
    }
    let store = store()?;
    match store.open(name) {
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => store.pull(name),
        result => result,
    }
}

fn publication(value: &str) -> Result<(SocketAddr, u16)> {
    let value = value.strip_suffix("/tcp").unwrap_or(value);
    let (bind, guest) = value.rsplit_once(':').ok_or(Error::InvalidArgument)?;
    let guest = guest.parse::<u16>().map_err(|_| Error::InvalidArgument)?;
    let addr = if let Ok(port) = bind.parse::<u16>() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        bind.parse().map_err(|_| Error::InvalidArgument)?
    };
    if guest == 0 {
        return Err(Error::InvalidArgument);
    }
    Ok((addr, guest))
}

fn interrupts() -> Result<std::sync::mpsc::Receiver<()>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    ctrlc::set_handler(move || {
        let _ = tx.try_send(());
    })
    .map_err(io::Error::other)?;
    Ok(rx)
}

fn stream(command: &Command) -> Result<ExitCode> {
    let signal = interrupts()?;
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().ok_or(Error::Stopped)?;
    let mut stdout = child.stdout.take().ok_or(Error::Stopped)?;
    let mut stderr = child.stderr.take().ok_or(Error::Stopped)?;
    // A terminal can stay open after the child exits. The CLI must not wait for it.
    thread::Builder::new()
        .name("cli-input".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut stdin);
        })?;
    let status = thread::scope(|scope| -> Result<_> {
        let errors = scope.spawn(|| io::copy(&mut stderr, &mut io::stderr()));
        let output = scope.spawn(|| io::copy(&mut stdout, &mut io::stdout()));
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if signal.recv_timeout(Duration::from_millis(20)).is_ok() {
                break child.stop(Duration::from_secs(10))?;
            }
        };
        errors.join().map_err(|_| Error::Stopped)??;
        output.join().map_err(|_| Error::Stopped)??;
        Ok(status)
    })?;
    Ok(ExitCode::from(status.exit_code))
}

fn launch(args: &[String], console: bool) -> Result<ExitCode> {
    let mut config = Config::default();
    let mut ports = Vec::new();
    let mut entry = None;
    let mut terminal = console;
    let mut args = args.iter().peekable();
    while let Some(flag) = args.next_if(|arg| arg.starts_with('-') && arg.as_str() != "-") {
        let mut next = || args.next().ok_or(Error::InvalidArgument);
        match flag.as_str() {
            "--" => break,
            "--aslr" => config.randomize_addresses = true,
            "--boot-log" => config.boot_log = true,
            "--entrypoint" => entry = Some(next()?.clone()),
            "-e" | "--env" => {
                let (key, value) = next()?.split_once('=').ok_or(Error::InvalidArgument)?;
                if key.is_empty() {
                    return Err(Error::InvalidArgument);
                }
                config.env.insert(key.into(), value.into());
            }
            "-p" | "--publish" => ports.push(publication(next()?)?),
            "-v" | "--volume" => {
                let spec = next()?;
                let (spec, writable) = match spec.rsplit_once(':') {
                    Some((spec, "rw")) => (spec, true),
                    Some((spec, "ro")) => (spec, false),
                    _ => (spec.as_str(), false),
                };
                let (host, guest) = spec.split_once(':').ok_or(Error::InvalidArgument)?;
                if guest.contains(':') {
                    return Err(Error::InvalidArgument);
                }
                let mount = Mount::new(host, guest)?;
                config
                    .mounts
                    .push(if writable { mount.writable() } else { mount });
            }
            "-i" => (),
            "-t" | "-it" | "-ti" => terminal = true,
            "-w" | "--workdir" => config.current_dir = Some(next()?.clone()),
            "-u" | "--user" => config.user = Some(next()?.clone()),
            "-m" | "--memory" => {
                config.memory_bytes = next()?
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_mul(1 << 20))
                    .ok_or(Error::InvalidArgument)?;
            }
            "--timeout" => {
                config.timeout = Some(Duration::from_secs(
                    next()?.parse().map_err(|_| Error::InvalidArgument)?,
                ))
            }
            "--max-output" => {
                config.max_output_bytes = next()?.parse().map_err(|_| Error::InvalidArgument)?
            }
            _ => return Err(Error::InvalidArgument),
        }
    }
    let source = if console {
        "-"
    } else {
        args.next().ok_or(Error::InvalidArgument)?
    };
    if source != "-" {
        config.image = Some(image(source)?);
    }
    let vm = Machine::boot(config)?;
    let mut published = Vec::new();
    for (addr, guest) in ports {
        let port = vm.publish_tcp(addr, guest)?;
        if addr.port() == 0 {
            eprintln!("{} -> {guest}/tcp", port.local_addr());
        }
        published.push(port);
    }
    let mut command = if let Some(program) = entry {
        let mut cmd = vm.command(program);
        cmd.args(args);
        cmd
    } else if source == "-" {
        let mut cmd = vm.command(args.next().map_or("sh", String::as_str));
        cmd.args(args);
        cmd
    } else {
        vm.entrypoint(args)?
    };
    if terminal {
        command.terminal(Terminal::default());
    }
    stream(&command)
}

fn run(args: &[String]) -> Result<ExitCode> {
    let (first, rest) = args.split_first().ok_or(Error::InvalidArgument)?;
    match first.as_str() {
        "-h" | "--help" | "help" => println!("{HELP}"),
        "version" | "--version" => println!(
            "rust-linux-native {} (linux/arm64)",
            env!("CARGO_PKG_VERSION")
        ),
        "run" | "console" => return launch(rest, first == "console"),
        "pull" | "rmi" => {
            if rest.is_empty() {
                return Err(Error::InvalidArgument);
            }
            let cache = store()?;
            for reference in rest {
                if first == "pull" {
                    cache.pull(reference)?;
                } else {
                    cache.remove(reference)?;
                }
                println!("{reference}");
            }
        }
        "images" => {
            if !rest.is_empty() {
                return Err(Error::InvalidArgument);
            }
            println!("REFERENCE\tIMAGE ID\tBYTES");
            for entry in store()?.list()? {
                println!("{}\t{}\t{}", entry.reference, &entry.id[..12], entry.bytes);
            }
        }
        "save" => {
            let [option, path, name] = rest else {
                return Err(Error::InvalidArgument);
            };
            if option != "-o" {
                return Err(Error::InvalidArgument);
            }
            let img = image(name)?;
            if path == "-" {
                img.write_to(io::stdout().lock())?;
            } else {
                img.write_to(File::create_new(path)?)?;
            }
        }
        #[cfg(unix)]
        "dockerd" => {
            let [option, addr] = rest else {
                return Err(Error::InvalidArgument);
            };
            let path = addr.strip_prefix("unix://").ok_or(Error::InvalidArgument)?;
            if option != "-H" || !Path::new(path).is_absolute() {
                return Err(Error::InvalidArgument);
            }
            let signal = interrupts()?;
            let _engine = rust_linux_native::Engine::listen(path, store()?)?;
            eprintln!("listening on {addr}");
            signal.recv().map_err(|_| Error::Stopped)?;
        }
        _ => {
            let mut args = args.iter().peekable();
            let verbose = args.next_if(|arg| arg.as_str() == "--boot-log").is_some();
            let escaped = args.next_if(|arg| arg.as_str() == "--").is_some();
            let program = args.next().ok_or(Error::InvalidArgument)?;
            if !escaped && program.starts_with('-') {
                return Err(Error::InvalidArgument);
            }
            let result = Command::new(program)
                .args(args)
                .boot_log(verbose)
                .output()?;
            io::stdout().write_all(&result.stdout)?;
            io::stderr().write_all(&result.stderr)?;
            return Ok(ExitCode::from(result.exit_code));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args = env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| Error::InvalidArgument))
        .collect::<Result<Vec<_>>>();
    match args.and_then(|args| run(&args)) {
        Ok(code) => code,
        Err(Error::InvalidArgument) => {
            eprintln!("{HELP}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("rust-linux-native: {e}");
            ExitCode::FAILURE
        }
    }
}
