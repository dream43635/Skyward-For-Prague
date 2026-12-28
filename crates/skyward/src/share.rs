//! Sharing over the WLAN joined by the recovery: adbd on its usual TCP port,
//! and a small HTTP file service rooted at internal storage.  Neither is
//! exposed until its switch is on and the WLAN has an address.

use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

const ADB_PORT: &str = "5555";
const HTTP_PORT: u16 = 8080;
const ROOT: &str = "/sdcard";

pub struct Shares {
    adb: Option<Child>,
    adb_retry: Option<Instant>,
    web: Option<WebServer>,
    web_retry: Option<Instant>,
}

impl Shares {
    pub fn new() -> Shares {
        Shares { adb: None, adb_retry: None, web: None, web_retry: None }
    }

    /// Follow the switches and the address the WLAN currently holds.
    pub fn sync(&mut self, ip: Option<Ipv4Addr>, adb_on: bool, files_on: bool) {
        self.sync_adb(adb_on && ip.is_some());
        self.sync_web(files_on && ip.is_some());
    }

    fn sync_adb(&mut self, want: bool) {
        if !want {
            self.stop_adb();
            return;
        }
        if let Some(child) = &mut self.adb {
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => {
                    let _ = skyward_sys::kmsg(&format!("wireless adb exited: {status}"));
                    self.adb = None;
                    self.adb_retry = Some(Instant::now() + Duration::from_secs(5));
                }
                Err(_) => return,
            }
        }
        if self.adb_retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        match start_adbd() {
            Ok(child) => {
                let _ = skyward_sys::kmsg(&format!("wireless adb listens on port {ADB_PORT}, pid {}", child.id()));
                self.adb = Some(child);
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("wireless adb did not start: {e:#}"));
                self.adb_retry = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }

    fn stop_adb(&mut self) {
        if let Some(mut child) = self.adb.take() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = Command::new("/system/bin/setprop").args(["service.adb.tcp.port", ""]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            let _ = skyward_sys::kmsg("wireless adb stopped");
        }
    }

    fn sync_web(&mut self, want: bool) {
        if !want {
            self.stop_web();
            return;
        }
        if self.web.is_some() {
            return;
        }
        if self.web_retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let root = match fs::canonicalize(ROOT) {
            Ok(path) => path,
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("LAN files: internal storage is not open: {e}"));
                self.web_retry = Some(Instant::now() + Duration::from_secs(5));
                return;
            }
        };
        match WebServer::start(root) {
            Ok(web) => {
                let _ = skyward_sys::kmsg(&format!("LAN files serves {ROOT} on port {HTTP_PORT}"));
                self.web = Some(web);
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("LAN files did not start: {e:#}"));
                self.web_retry = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }

    fn stop_web(&mut self) {
        if let Some(web) = self.web.take() {
            drop(web);
            let _ = skyward_sys::kmsg("LAN files stopped");
        }
    }
}

impl Drop for Shares {
    fn drop(&mut self) {
        self.stop_adb();
        self.stop_web();
    }
}

fn start_adbd() -> Result<Child> {
    // The USB daemon already started by init stays where it is: this one
    // only listens for ADB over TCP.  It keeps trying to bind the USB
    // endpoint too, so its complaints go to a file rather than to the UI.
    let _ = Command::new("/system/bin/setprop").args(["service.adb.tcp.port", ADB_PORT]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let log = File::create("/tmp/skyward-adbd.log").context("open the adbd log")?;
    let errors = log.try_clone()?;
    let mut cmd = Command::new("/system/bin/adbd");
    cmd.args(["--root_seclabel=u:r:su:s0", "--device_banner=recovery"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(errors));
    cmd.spawn().context("start adbd for TCP")
}

struct WebServer {
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WebServer {
    fn start(root: PathBuf) -> Result<WebServer> {
        let listener = TcpListener::bind(("0.0.0.0", HTTP_PORT)).with_context(|| format!("listen on port {HTTP_PORT}"))?;
        listener.set_nonblocking(true)?;
        let alive = Arc::new(AtomicBool::new(true));
        let keep = alive.clone();
        let thread = thread::Builder::new()
            .name("lan-files".into())
            .spawn(move || {
                while keep.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let root = root.clone();
                            let alive = keep.clone();
                            let _ = thread::Builder::new().name("lan-http".into()).spawn(move || {
                                let _ = handle(stream, &root, &alive);
                            });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(20)),
                        Err(_) => thread::sleep(Duration::from_millis(100)),
                    }
                }
            })
            .context("start the LAN file thread")?;
        Ok(WebServer { alive, thread: Some(thread) })
    }
}

impl Drop for WebServer {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn plain(out: &mut TcpStream, code: u16, message: &str) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {code} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{message}",
        reason(code),
        message.len()
    )?;
    out.flush()
}

fn json(out: &mut TcpStream, code: u16, body: &str) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {code} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        reason(code),
        body.len()
    )?;
    out.flush()
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return percent_decode(v);
        }
    }
    None
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn relative(text: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in Path::new(text.trim_start_matches('/')).components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn existing(root: &Path, text: &str) -> std::result::Result<PathBuf, &'static str> {
    let rel = relative(text).ok_or("路径无效")?;
    if rel.as_os_str().is_empty() {
        return Ok(root.to_path_buf());
    }
    let path = root.join(rel);
    let meta = fs::symlink_metadata(&path).map_err(|_| "文件或文件夹不存在")?;
    if meta.file_type().is_symlink() {
        return Err("不支持符号链接");
    }
    let path = path.canonicalize().map_err(|_| "文件或文件夹不存在")?;
    if !path.starts_with(root) {
        return Err("路径无效");
    }
    Ok(path)
}

fn fresh(root: &Path, text: &str) -> std::result::Result<PathBuf, &'static str> {
    let rel = relative(text).ok_or("路径无效")?;
    let name = rel.file_name().ok_or("路径无效")?;
    let parent_rel = rel.parent().unwrap_or(Path::new(""));
    let parent = root.join(parent_rel).canonicalize().map_err(|_| "目标文件夹不存在")?;
    if !parent.starts_with(root) {
        return Err("路径无效");
    }
    Ok(parent.join(name))
}

fn handle(mut stream: TcpStream, root: &Path, alive: &AtomicBool) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
    let reader_stream = stream.try_clone()?;
    let mut reader = BufReader::new(reader_stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? > 8192 || !line.ends_with('\n') {
        return plain(&mut stream, 400, "请求无效");
    }
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return plain(&mut stream, 400, "请求无效");
    };
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut length = None;
    for _ in 0..80 {
        line.clear();
        if reader.read_line(&mut line)? > 8192 {
            return plain(&mut stream, 400, "请求头过大");
        }
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<u64>().ok();
            }
        }
    }
    if !alive.load(Ordering::Relaxed) {
        return plain(&mut stream, 403, "服务已关闭");
    }
    let (route, query) = target.split_once('?').unwrap_or((&target, ""));
    let path = query_value(query, "path").unwrap_or_default();
    match (method.as_str(), route) {
        ("GET", "/") => {
            write!(
                &mut stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                PAGE.len()
            )?;
            stream.write_all(PAGE.as_bytes())?;
            stream.flush()
        }
        ("GET", "/favicon.ico") => plain(&mut stream, 404, ""),
        ("GET", "/api/list") => list(&mut stream, root, &path),
        ("GET", "/api/file") => download(&mut stream, root, &path),
        ("PUT", "/api/file") => upload(&mut reader, &mut stream, root, &path, length, query.contains("overwrite=1")),
        ("POST", "/api/mkdir") => mkdir(&mut stream, root, &path),
        ("POST", "/api/delete") => delete(&mut stream, root, &path),
        ("GET" | "POST" | "PUT" | "DELETE", _) => plain(&mut stream, 404, "没有这个接口"),
        _ => plain(&mut stream, 405, "不支持的请求"),
    }
}

fn list(stream: &mut TcpStream, root: &Path, text: &str) -> io::Result<()> {
    let dir = match existing(root, text) {
        Ok(path) if path.is_dir() => path,
        Ok(_) => return plain(stream, 400, "不是文件夹"),
        Err(e) => return plain(stream, 404, e),
    };
    let mut entries = Vec::new();
    match fs::read_dir(&dir) {
        Ok(read) => {
            for entry in read.flatten() {
                let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let is_dir = meta.is_dir();
                let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                entries.push((is_dir, entry.file_name().to_string_lossy().into_owned(), meta.len(), mtime));
            }
        }
        Err(_) => return plain(stream, 403, "无法读取文件夹"),
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let mut body = String::from("{\"path\":");
    body.push_str(&json_string(text.trim_matches('/')));
    body.push_str(",\"entries\":[");
    for (i, (is_dir, name, size, mtime)) in entries.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        let _ = write!(body, "{{\"name\":{},\"dir\":{},\"size\":{size},\"mtime\":{mtime}}}", json_string(name), is_dir);
    }
    body.push_str("]}");
    json(stream, 200, &body)
}

fn download(stream: &mut TcpStream, root: &Path, text: &str) -> io::Result<()> {
    let path = match existing(root, text) {
        Ok(path) if path.is_file() => path,
        Ok(_) => return plain(stream, 400, "不是文件"),
        Err(e) => return plain(stream, 404, e),
    };
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(_) => return plain(stream, 403, "无法打开文件"),
    };
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"download\"; filename*=UTF-8''{}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        file.metadata().map(|m| m.len()).unwrap_or(0),
        percent_encode(&name)
    )?;
    io::copy(&mut file, stream)?;
    stream.flush()
}

fn upload(
    reader: &mut BufReader<TcpStream>,
    stream: &mut TcpStream,
    root: &Path,
    text: &str,
    length: Option<u64>,
    overwrite: bool,
) -> io::Result<()> {
    let Some(length) = length else { return plain(stream, 411, "需要 Content-Length") };
    let path = match fresh(root, text) {
        Ok(path) => path,
        Err(e) => return plain(stream, 400, e),
    };
    if path.file_name().is_none() {
        return plain(stream, 400, "路径无效");
    }
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return plain(stream, 403, "不支持符号链接");
        }
        if meta.is_dir() {
            return plain(stream, 409, "同名文件夹已存在");
        }
        if !overwrite {
            return plain(stream, 409, "同名文件已存在");
        }
    }
    let mut file = match File::create(&path) {
        Ok(file) => file,
        Err(_) => return plain(stream, 403, "无法写入文件"),
    };
    if io::copy(&mut reader.take(length), &mut file).ok() != Some(length) {
        drop(file);
        let _ = fs::remove_file(&path);
        return plain(stream, 400, "上传中断");
    }
    drop(file);
    json(stream, 201, "{\"ok\":true}")
}

fn mkdir(stream: &mut TcpStream, root: &Path, text: &str) -> io::Result<()> {
    let path = match fresh(root, text) {
        Ok(path) => path,
        Err(e) => return plain(stream, 400, e),
    };
    if path.file_name().is_none() {
        return plain(stream, 400, "路径无效");
    }
    if fs::symlink_metadata(&path).is_ok() {
        return plain(stream, 409, "同名文件或文件夹已存在");
    }
    match fs::create_dir(&path) {
        Ok(()) => json(stream, 201, "{\"ok\":true}"),
        Err(_) => plain(stream, 403, "无法新建文件夹"),
    }
}

fn delete(stream: &mut TcpStream, root: &Path, text: &str) -> io::Result<()> {
    let path = match existing(root, text) {
        Ok(path) => path,
        Err(e) => return plain(stream, 404, e),
    };
    if path == root {
        return plain(stream, 403, "不能删除根目录");
    }
    let result = if path.is_dir() { fs::remove_dir_all(&path) } else { fs::remove_file(&path) };
    match result {
        Ok(()) => json(stream, 200, "{\"ok\":true}"),
        Err(_) => plain(stream, 403, "无法删除"),
    }
}

const PAGE: &str = r###"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1">
<title>Skyward 文件服务</title>
<style>
:root{color-scheme:dark;--bg:#0b1020;--card:#171d30;--line:#2a324c;--fg:#eef2ff;--muted:#8993b3;--accent:#6d8cff;--danger:#ff6b7a}
*{box-sizing:border-box}body{margin:0;background:radial-gradient(1200px 700px at 80% -10%,#24336d 0,transparent 60%),var(--bg);color:var(--fg);font:15px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;min-height:100vh}
.wrap{max-width:920px;margin:0 auto;padding:22px 16px 60px}
header{display:flex;align-items:center;gap:11px;margin:4px 0 5px}h1{font-size:22px;font-weight:650;letter-spacing:.2px;margin:0}
.dot{width:34px;height:34px;border-radius:11px;background:linear-gradient(135deg,#6d8cff,#9d7bff);display:grid;place-items:center;font-weight:700}
p.sub{color:var(--muted);margin:0 0 18px;font-size:13px}
.bar{display:flex;gap:8px;flex-wrap:wrap;margin-bottom:12px}
button,.btn{border:1px solid var(--line);background:var(--card);color:var(--fg);border-radius:11px;padding:9px 13px;font:inherit;cursor:pointer;transition:.15s}
button:hover,.btn:hover{border-color:#5066b8;background:#202945}button:disabled{opacity:.45;cursor:default}
button.primary{background:var(--accent);border-color:transparent;color:#07102b;font-weight:650}
.crumbs{display:flex;flex-wrap:wrap;align-items:center;gap:4px;margin:0 0 12px;min-height:30px;color:var(--muted);font-size:13px}
.crumbs button{padding:4px 8px;background:transparent;border-color:transparent;color:#aeb9e8;border-radius:7px}.crumbs button:hover{background:#1b2440}
.list{background:rgba(23,29,48,.82);border:1px solid var(--line);border-radius:16px;overflow:hidden}
.row{display:grid;grid-template-columns:36px minmax(0,1fr) auto;align-items:center;gap:10px;padding:11px 13px;border-bottom:1px solid rgba(42,50,76,.72)}
.row:last-child{border-bottom:0}.row:hover{background:rgba(42,56,104,.28)}
.ico{width:34px;height:34px;border-radius:10px;display:grid;place-items:center;background:#26304a;font-size:17px}.ico.dir{background:#3a321e}
.name{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-weight:520}.meta{color:var(--muted);font-size:12px;margin-top:1px}
.acts{display:flex;gap:6px}.acts button{padding:5px 9px;font-size:12px;background:transparent}.del{color:var(--danger);border-color:#482c39}
.empty{text-align:center;color:var(--muted);padding:46px 12px}.empty .big{font-size:30px;margin-bottom:8px}
#msg{position:fixed;left:50%;bottom:24px;transform:translateX(-50%) translateY(15px);max-width:90vw;padding:10px 16px;border-radius:11px;background:#222c4c;border:1px solid #3d4c80;box-shadow:0 10px 32px #0008;opacity:0;pointer-events:none;transition:.2s;z-index:5}
#msg.on{opacity:1;transform:translateX(-50%)}.ok{color:#9de7bb}.err{color:#ffb1ba}
#prog{height:4px;border-radius:4px;background:#26304a;overflow:hidden;margin:0 0 12px;display:none}#prog i{display:block;height:100%;width:0;background:var(--accent);transition:width .12s}
@media(max-width:520px){.wrap{padding:16px 12px 48px}.acts button{padding:5px 7px}.row{grid-template-columns:32px minmax(0,1fr) auto;gap:7px;padding:10px 11px}}
</style></head><body><div class="wrap">
<header><div class="dot">S</div><h1>Skyward 文件服务</h1></header>
<p class="sub">局域网内访问内置存储 · 上传、下载、整理文件</p>
<div class="crumbs" id="crumbs"></div>
<div class="bar"><button class="primary" id="up">上传文件</button><button id="mkdir">新建文件夹</button><button id="refresh">刷新</button></div>
<input id="pick" type="file" multiple hidden><div id="prog"><i></i></div>
<div class="list" id="list"><div class="empty"><div class="big">…</div>正在读取</div></div>
<div id="msg"></div></div>
<script>
const $=id=>document.getElementById(id);let cwd="",busy=false,msgTimer;
const enc=p=>encodeURIComponent(p);
function say(t,ok=true){const m=$("msg");m.textContent=t;m.className="on "+(ok?"ok":"err");clearTimeout(msgTimer);msgTimer=setTimeout(()=>m.className="",3800)}
function size(n){if(n<1024)return n+" B";let u=["KB","MB","GB","TB"],i=-1;do{n/=1024;i++}while(n>=1024&&i<u.length-1);return n.toFixed(n<10?1:0)+" "+u[i]}
function since(s){if(!s)return"";const d=new Date(s*1000);return d.toLocaleString("zh-CN",{month:"2-digit",day:"2-digit",hour:"2-digit",minute:"2-digit"})}
function drawCrumbs(){const c=$("crumbs");c.innerHTML="";let parts=cwd?cwd.split("/"):[];let mk=(label,path)=>{let b=document.createElement("button");b.textContent=label;b.onclick=()=>go(path);c.appendChild(b)};mk("内置存储","");let acc="";for(const p of parts){c.appendChild(document.createTextNode("/"));acc=acc?acc+"/"+p:p;mk(p,acc)}}
async function go(path){cwd=path;drawCrumbs();await load()}
async function load(){try{const r=await fetch("/api/list?path="+enc(cwd),{cache:"no-store"});if(!r.ok)throw new Error(await r.text());const d=await r.json();render(d.entries)}catch(e){$("list").innerHTML='<div class="empty"><div class="big">!</div>'+esc(String(e.message||e))+"</div>"}}
function esc(t){return t.replace(/[&<>"']/g,c=>({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;","'":"&#39;"}[c]))}
function render(entries){const l=$("list");l.innerHTML="";if(!entries.length){l.innerHTML='<div class="empty"><div class="big">∅</div>这里还是空的</div>';return}
for(const e of entries){let p=cwd?cwd+"/"+e.name:e.name;let row=document.createElement("div");row.className="row";
let ico=document.createElement("div");ico.className="ico"+(e.dir?" dir":"");ico.textContent=e.dir?"▸":"▤";
let mid=document.createElement("div");mid.style.minWidth="0";let n=document.createElement("div");n.className="name";n.textContent=e.name;n.title=e.name;let md=document.createElement("div");md.className="meta";md.textContent=e.dir?"文件夹":size(e.size)+(e.mtime?" · "+since(e.mtime):"");mid.append(n,md);
let acts=document.createElement("div");acts.className="acts";let del=document.createElement("button");del.className="del";del.textContent="删除";del.onclick=ev=>{ev.stopPropagation();remove(p,e.dir)};acts.append(del);
row.append(ico,mid,acts);row.onclick=()=>{if(busy)return;if(e.dir)go(p);else location.href="/api/file?path="+enc(p)};l.append(row)}}
async function remove(p,dir){if(busy)return;if(!confirm("确定删除 "+(dir?"文件夹（含里面所有内容）":"文件")+"：\n"+p+" ？\n此操作不可恢复。"))return;busy=true;try{const r=await fetch("/api/delete?path="+enc(p),{method:"POST"});if(!r.ok)throw new Error(await r.text());say("已删除")}catch(e){say(String(e.message||e),false)}finally{busy=false;load()}}
$("refresh").onclick=()=>load();$("up").onclick=()=>$("pick").click();
$("pick").onchange=async()=>{let files=[...$("pick").files];$("pick").value="";if(!files.length)return;busy=true;let ok=0,bad=0;const box=$("list");let names=new Set([...box.querySelectorAll(".name")].map(x=>x.textContent));for(let i=0;i<files.length;i++){let f=files[i];let p=cwd?cwd+"/"+f.name:f.name;let overwrite=names.has(f.name);if(overwrite&&!confirm("同名文件已存在，覆盖？\n"+f.name))continue;let bar=$("prog");bar.style.display="block";bar.firstElementChild.style.width=(i/files.length*100)+"%";try{let r=await fetch("/api/file?path="+enc(p)+(overwrite?"&overwrite=1":""),{method:"PUT",body:f});if(!r.ok)throw new Error(await r.text());ok++}catch(e){bad++;say(f.name+"："+String(e.message||e),false)}}let bar=$("prog");bar.firstElementChild.style.width="100%";setTimeout(()=>{bar.style.display="none";bar.firstElementChild.style.width="0"},350);busy=false;$("pick").disabled=false;if(ok)say("已上传 "+ok+" 个文件"+(bad?"，失败 "+bad:""),bad===0);await load()};
$("mkdir").onclick=async()=>{if(busy)return;let name=prompt("新文件夹名称：");if(!name)return;if(!name.trim()||/[\/\\]/.test(name)||name==="."||name===".."){say("名称无效",false);return}let p=cwd?cwd+"/"+name:name;if(busy)return;busy=true;try{let r=await fetch("/api/mkdir?path="+enc(p),{method:"POST"});if(!r.ok)throw new Error(await r.text());say("已新建文件夹")}catch(e){say(String(e.message||e),false)}finally{busy=false;load()}};
go("");$("pick").disabled=false;
</script></body></html>"###;
