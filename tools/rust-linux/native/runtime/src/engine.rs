//! Local, noninteractive subset of the Docker Engine API.
mod container;
use crate::{CachedImage, Error, ImageStore, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use container::Container;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};
use tiny_http::{Header, Request, Response, Server};

/// A local Docker endpoint. Use a socket inside a private directory. Dropping
/// the guard stops the listener and closes all its machines.
pub struct Engine {
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn listen(path: impl AsRef<Path>, images: ImageStore) -> Result<Self> {
        let path = path.as_ref();
        let server = Server::http_unix(path).map_err(io::Error::other)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let stopped = Arc::new(AtomicBool::new(false));
        let signal = stopped.clone();
        let daemon = Arc::new(Daemon {
            images,
            containers: Mutex::default(),
            execs: Mutex::default(),
        });
        let worker = thread::Builder::new()
            .name("docker-listen".into())
            .spawn(move || {
                let mut workers = Vec::<JoinHandle<()>>::new();
                while !signal.load(Ordering::Acquire) {
                    let Ok(req) = server.recv_timeout(Duration::from_millis(50)) else {
                        break;
                    };
                    let Some(req) = req else {
                        continue;
                    };
                    workers.retain(|w| !w.is_finished());
                    if workers.len() >= 64 {
                        let _ = req.respond(Response::empty(503));
                        continue;
                    }
                    let daemon = daemon.clone();
                    if let Ok(worker) =
                        thread::Builder::new()
                            .name("docker-request".into())
                            .spawn(move || {
                                let _ = daemon.handle(req);
                            })
                    {
                        workers.push(worker);
                    }
                }
                if let Ok(mut containers) = daemon.containers.lock() {
                    for (_, c) in containers.drain() {
                        c.close();
                    }
                }
            })?;
        Ok(Self {
            stopped,
            worker: Some(worker),
        })
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Exec {
    container: Arc<Container>,
    options: Value,
    code: Option<u8>,
}
struct Daemon {
    images: ImageStore,
    containers: Mutex<HashMap<String, Arc<Container>>>,
    execs: Mutex<HashMap<String, Exec>>,
}

fn next_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:x}",
        Sha256::digest(format!("{:?}/{seq}", SystemTime::now()))
    )
}

enum Reply {
    Body(u16, &'static str, Vec<u8>),
    Attach(Arc<Container>),
    Wait(Arc<Container>),
    Archive(String, Vec<u8>),
    Exec(String),
}
fn json(code: u16, value: Value) -> Reply {
    Reply::Body(code, "application/json", value.to_string().into_bytes())
}
fn empty() -> Reply {
    Reply::Body(204, "application/json", Vec::new())
}
fn missing(name: &str) -> Reply {
    json(404, json!({"message":format!("No such object: {name}")}))
}
fn header(key: &str, value: &str) -> io::Result<Header> {
    Header::from_bytes(key.as_bytes(), value.as_bytes())
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn image_info(entry: &CachedImage) -> Value {
    json!({"Id":format!("sha256:{}",entry.id),"RepoTags":[entry.reference],"RepoDigests":[],
        "Size":entry.bytes,"VirtualSize":entry.bytes,"Os":"linux","Architecture":"arm64","Created":0,
        "RootFS":{"Type":"layers","Layers":[]}})
}

type Query = BTreeMap<String, String>;
fn param<'a>(q: &'a Query, key: &str) -> &'a str {
    q.get(key).map_or("", String::as_str)
}

impl Daemon {
    fn handle(&self, mut req: Request) -> Result<()> {
        let (path, query) = req.url().split_once('?').unwrap_or((req.url(), ""));
        let query: Query = form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        let path = path.trim_start_matches('/');
        let path = match path.split_once('/') {
            Some((v, tail)) if v.starts_with("v1.") => tail,
            _ => path,
        };
        let path = percent_encoding::percent_decode_str(path)
            .decode_utf8_lossy()
            .into_owned();
        let mut body = Vec::new();
        // tiny_http exposes the full-duplex connection to an upgrade request.
        // Reading until EOF would wait for the client to close before the 101.
        let upgrade = req.headers().iter().any(|h| h.field.equiv("Upgrade"));
        let max_body = if req.method().as_str() == "PUT" && path.ends_with("/archive") {
            16 << 20
        } else {
            1 << 20
        };
        let limit = if upgrade {
            req.body_length().unwrap_or(0).min(max_body + 1)
        } else {
            max_body + 1
        };
        req.as_reader().take(limit as u64).read_to_end(&mut body)?;
        if body.len() > max_body {
            req.respond(Response::empty(413))?;
            return Ok(());
        }
        let method = req.method().as_str();
        let reply = self
            .route(method, &path, &query, &body)
            .unwrap_or_else(|e| {
                let code = match e {
                    Error::Io(ref err) if err.kind() == io::ErrorKind::NotFound => 404,
                    Error::InvalidArgument | Error::Configuration(_) => 400,
                    _ => 500,
                };
                json(code, json!({"message":e.to_string()}))
            });
        match reply {
            Reply::Body(code, kind, data) => {
                let response = Response::from_data(data)
                    .with_status_code(code)
                    .with_header(header("Content-Type", kind)?)
                    .with_header(header("API-Version", "1.47")?)
                    .with_header(header("OSType", "linux")?);
                req.respond(response)?;
            }
            Reply::Archive(stat, bytes) => {
                req.respond(
                    Response::from_data(bytes)
                        .with_header(header("Content-Type", "application/x-tar")?)
                        .with_header(header("X-Docker-Container-Path-Stat", &stat)?),
                )?;
            }
            Reply::Attach(container) => {
                container.attach(req.upgrade("tcp", Response::empty(101)))?
            }
            Reply::Wait(c) => {
                // docker run waits for these headers before sending /start.
                let mut stream = req.into_writer();
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")?;
                stream.flush()?;
                let code = c.wait()?;
                if c.config["HostConfig"]["AutoRemove"] == true {
                    self.remove(&c)?;
                }
                let data = json!({"StatusCode":code}).to_string();
                write!(stream, "{:x}\r\n{data}\r\n0\r\n\r\n", data.len())?;
                stream.flush()?;
            }
            Reply::Exec(id) => {
                let mut stream = req.upgrade("tcp", Response::empty(101));
                let (container, options) = {
                    let execs = self.execs.lock().map_err(|_| Error::Stopped)?;
                    let exec = execs.get(&id).ok_or(Error::Stopped)?;
                    (exec.container.clone(), exec.options.clone())
                };
                let result = run_exec(&container, &options);
                let mut bytes = Vec::new();
                let code = match result {
                    Ok(output) => {
                        if !output.stdout.is_empty() {
                            container::frame(&mut bytes, 1, &output.stdout);
                        }
                        if !output.stderr.is_empty() {
                            container::frame(&mut bytes, 2, &output.stderr);
                        }
                        output.exit_code
                    }
                    Err(e) => {
                        container::frame(&mut bytes, 2, e.to_string().as_bytes());
                        125
                    }
                };
                if let Some(exec) = self.execs.lock().map_err(|_| Error::Stopped)?.get_mut(&id) {
                    exec.code = Some(code);
                }
                stream.write_all(&bytes)?;
                stream.flush()?;
            }
        }
        Ok(())
    }
    fn route(&self, method: &str, path: &str, q: &Query, body: &[u8]) -> Result<Reply> {
        match (method, path) {
            ("HEAD" | "GET", "_ping") => return Ok(Reply::Body(200, "text/plain", b"OK".to_vec())),
            ("GET", "version") => {
                return Ok(json(
                    200,
                    json!({"Version":env!("CARGO_PKG_VERSION"),"ApiVersion":"1.47","MinAPIVersion":"1.41","Os":"linux","Arch":"arm64","Platform":{"Name":"rust-linux-native"}}),
                ));
            }
            ("GET", "info") => {
                return Ok(json(
                    200,
                    json!({"Name":"rust-linux","OSType":"linux","Architecture":"aarch64","ServerVersion":env!("CARGO_PKG_VERSION"),"Driver":"memory","NCPU":1}),
                ));
            }
            ("GET", "images/json") => {
                return Ok(json(
                    200,
                    Value::Array(self.images.list()?.iter().map(image_info).collect()),
                ));
            }
            ("POST", "images/create") => {
                let mut name = param(q, "fromImage").to_owned();
                let tag = param(q, "tag");
                if !tag.is_empty() {
                    name.push(if tag.starts_with("sha256:") { '@' } else { ':' });
                    name.push_str(tag);
                }
                self.images.pull(&name)?;
                return Ok(json(200, json!({"status":format!("Pulled {name}")})));
            }
            ("POST", "containers/create") => return self.create(q, body),
            ("GET", "containers/json") => {
                let containers = self.containers.lock().map_err(|_| Error::Stopped)?;
                let mut rows = Vec::new();
                for c in containers.values() {
                    if !c.running() && !matches!(param(q, "all"), "1" | "true") {
                        continue;
                    }
                    let mut row = c.inspect();
                    row["State"] = row["State"]["Status"].take();
                    row["Status"] = row["State"].clone();
                    row["Command"] = json!(container::strings(&c.config["Cmd"])?.join(" "));
                    rows.push(row);
                }
                return Ok(json(200, Value::Array(rows)));
            }
            _ => (),
        }
        if let Some(name) = path.strip_prefix("images/") {
            let name = name.strip_suffix("/json").unwrap_or(name);
            let Some(entry) = self.images.find(name)? else {
                return Ok(missing(name));
            };
            if method == "DELETE" {
                self.images.remove(&entry.reference)?;
                return Ok(json(200, json!([{"Untagged":entry.reference}])));
            }
            if method == "GET" {
                let mut info = image_info(&entry);
                info["Created"] = json!("1970-01-01T00:00:00Z");
                info["Config"] = self.images.open(&entry.reference)?.metadata()["config"].take();
                return Ok(json(200, info));
            }
        }
        let parts: Vec<_> = path.split('/').collect();
        if let ["exec", id, action] = parts.as_slice() {
            let execs = self.execs.lock().map_err(|_| Error::Stopped)?;
            let Some(exec) = execs.get(*id) else {
                return Ok(missing(id));
            };
            return Ok(match (method, *action) {
                ("POST", "start") if exec.code.is_none() => Reply::Exec(id.to_string()),
                ("GET", "json") => json(
                    200,
                    json!({"ID":id,"Running":exec.code.is_none(),"ExitCode":exec.code,"ContainerID":exec.container.id}),
                ),
                _ => missing(path),
            });
        }
        let ["containers", key, rest @ ..] = parts.as_slice() else {
            return Ok(missing(path));
        };
        let Some(c) = self.container(key)? else {
            return Ok(missing(key));
        };
        let response = match (method, rest) {
            ("GET", ["json"]) => json(200, c.inspect()),
            ("HEAD" | "GET" | "PUT", ["archive"]) => archive(&c, method, param(q, "path"), body)?,
            ("POST", ["start"]) => {
                c.start()?;
                empty()
            }
            ("POST", ["attach"]) => Reply::Attach(c.clone()),
            ("POST", ["wait"]) => Reply::Wait(c.clone()),
            ("POST", ["stop"]) => {
                c.stop(Duration::from_secs(
                    param(q, "t").parse::<u64>().unwrap_or(10).min(60),
                ))?;
                empty()
            }
            ("POST", ["kill"]) => {
                let signal = param(q, "signal");
                c.signal(if signal.is_empty() { "KILL" } else { signal })?;
                empty()
            }
            ("GET", ["logs"]) => Reply::Body(200, "application/vnd.docker.raw-stream", c.logs()),
            ("DELETE", []) => {
                if c.running() && !matches!(param(q, "force"), "1" | "true") {
                    return Ok(json(409, json!({"message":"container is running"})));
                }
                self.remove(&c)?;
                empty()
            }
            ("POST", ["exec"]) => {
                if !c.running() {
                    return Ok(json(409, json!({"message":"container is stopped"})));
                }
                let options: Value =
                    serde_json::from_slice(body).map_err(|_| Error::InvalidArgument)?;
                if options["Tty"] == true
                    || options["AttachStdin"] == true
                    || options["Privileged"] == true
                {
                    return Err(Error::InvalidArgument);
                }
                let id = next_id();
                self.execs.lock().map_err(|_| Error::Stopped)?.insert(
                    id.clone(),
                    Exec {
                        container: c,
                        options,
                        code: None,
                    },
                );
                json(201, json!({"Id":id}))
            }
            _ => missing(path),
        };
        Ok(response)
    }

    fn create(&self, q: &Query, body: &[u8]) -> Result<Reply> {
        let config: Value = serde_json::from_slice(body).map_err(|_| Error::InvalidArgument)?;
        let image = config["Image"].as_str().ok_or(Error::InvalidArgument)?;
        let Some(entry) = self.images.find(image)? else {
            return Ok(missing(&format!("image {image}")));
        };
        let id = next_id();
        let name = q
            .get("name")
            .cloned()
            .unwrap_or_else(|| id[..12].to_owned());
        if name.is_empty() || name.contains('/') {
            return Err(Error::InvalidArgument);
        }
        let c = Container::create(
            id.clone(),
            name,
            config,
            self.images.open(&entry.reference)?,
        )?;
        let mut containers = self.containers.lock().map_err(|_| Error::Stopped)?;
        if containers.values().any(|other| other.name == c.name) {
            return Ok(json(409, json!({"message":"name already exists"})));
        }
        containers.insert(id.clone(), c);
        Ok(json(201, json!({"Id":id,"Warnings":[]})))
    }
    fn container(&self, key: &str) -> Result<Option<Arc<Container>>> {
        let containers = self.containers.lock().map_err(|_| Error::Stopped)?;
        let mut matches = containers
            .values()
            .filter(|c| c.name == key || (!key.is_empty() && c.id.starts_with(key)));
        let found = matches.next().cloned();
        if matches.next().is_some() {
            return Err(Error::InvalidArgument);
        }
        Ok(found)
    }
    fn remove(&self, c: &Container) -> Result<()> {
        self.containers
            .lock()
            .map_err(|_| Error::Stopped)?
            .remove(&c.id);
        self.execs
            .lock()
            .map_err(|_| Error::Stopped)?
            .retain(|_, e| e.container.id != c.id);
        c.close();
        Ok(())
    }
}
fn run_exec(container: &Container, options: &Value) -> Result<crate::Output> {
    let args = container::strings(&options["Cmd"])?;
    let (program, args) = args.split_first().ok_or(Error::InvalidArgument)?;
    let mut cmd = container.vm.command(program);
    cmd.args(args);
    container::configure(&mut cmd, &container.config)?;
    container::configure(&mut cmd, options)?;
    cmd.output()
}

fn archive(c: &Container, method: &str, path: &str, data: &[u8]) -> Result<Reply> {
    if path.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let directory = path.ends_with('/') || path.ends_with("/.");
    let name = path.trim_end_matches("/.").trim_end_matches('/');
    let name = if name.is_empty() { "/" } else { name };
    let fs = c.vm.fs();
    let meta = if directory {
        fs.metadata(name)
    } else {
        fs.symlink_metadata(name)
    };
    let meta = match meta {
        Err(Error::Guest(e)) if e.contains("No such file") => return Ok(missing(name)),
        other => other?,
    };
    if (directory || method == "PUT") && !meta.is_dir() {
        return Err(Error::Configuration("expected directory"));
    }
    if method == "PUT" {
        c.vm.copy_to(name, data)?;
        return Ok(json(200, json!({})));
    }
    let mut mode = meta.mode & 0o777;
    if meta.is_dir() {
        mode |= 1 << 31;
    }
    let mut link = String::new();
    if meta.is_symlink() {
        mode |= 1 << 27;
        link = fs.read_link(name)?;
    }
    let file = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("/");
    let stat = json!({"name":file,"size":meta.len,"mode":mode,"linkTarget":link});
    let mut bytes = Vec::new();
    if method == "GET" {
        c.vm.copy_from(name, &mut bytes)?;
    }
    Ok(Reply::Archive(STANDARD.encode(stat.to_string()), bytes))
}
