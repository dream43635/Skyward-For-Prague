use super::{AeraButton, AeraPage, AeraRow, Package, Plugin, Kind, model};
use super::protocol::{self, *};
use anyhow::{Context, Result, bail, ensure};
use std::{
    cell::RefCell,
    fs,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Ui {
    pub plugins: Vec<Plugin>,
    pub error: Option<String>,
    pub page: Option<AeraPage>,
    pub active: Option<String>,
    pub busy: bool,
}

pub fn plugin_dir() -> std::path::PathBuf {
    std::path::PathBuf::from("/sdcard/Skyward/plugin")
}

pub struct Session {
    channel: OwnedFd,
    child: Child,
    _root: tempfile::TempDir,
    pub plugin: Plugin,
    started: Instant,
    connected: bool,
    features: u32,
    visible: AeraPage,
    pending: Option<AeraPage>,
    pub exited: bool,
    pub error: Option<String>,
}

impl Session {
    pub fn start(mut package: Package, locale: &str) -> Result<Self> {
        ensure!(package.plugin.kind == Kind::Ui, "this package is not an AERA UI plugin");
        ensure!(unsafe { libc::geteuid() } == 0, "AERA plugins need the recovery root account");
        let root = tempfile::Builder::new().prefix("aera-p2-").tempdir_in("/tmp")?;
        let program = package.stage(root.path())?;
        let loader = root.path().join("lib/ld-musl-aarch64.so.1");
        let loader_present = match fs::symlink_metadata(&loader) {
            Ok(meta) => {
                use std::os::unix::fs::MetadataExt;
                ensure!(meta.is_file() && meta.uid() == 0 && meta.mode() & 0o111 != 0, "invalid packaged loader");
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let runtime = root.path().to_owned();
        let setup = |cmd: &mut Command| {
            cmd.env_clear()
                .env("PATH", format!("{}/usr/bin:/system/bin:/system/xbin:/vendor/bin:/vendor/xbin:/sbin", runtime.display()))
                .env("HOME", "/tmp").env("TMPDIR", "/tmp")
                .env("AERA_PLUGIN_FD", "4").env("AERA_HOST_API", "2")
                .env("AERA_PLUGIN_ROOT", &runtime).env("AERA_LOCALE", locale)
                .env("LANG", format!("{locale}.UTF-8"))
                .env("XDG_DATA_DIRS", runtime.join("usr/share"))
                .current_dir(&runtime)
                .arg("--aera-host-api=2");
        };
        let mut command = Command::new(&program);
        setup(&mut command);
        let fallback = loader_present.then(|| {
            let mut cmd = Command::new(&loader);
            cmd.arg("--library-path").arg(format!("{0}/usr/lib:{0}/lib", runtime.display())).arg(&program);
            setup(&mut cmd);
            cmd
        });
        Self::launch(command, fallback, root, package.plugin)
    }

    fn launch(command: Command, fallback: Option<Command>, root: tempfile::TempDir, plugin: Plugin) -> Result<Self> {
        let descriptor_limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        ensure!((10..=1_048_576).contains(&descriptor_limit), "unsupported descriptor limit");
        let mut pair = [-1; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let (host, worker) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        let inherited = unsafe { libc::fcntl(worker.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
        if inherited < 0 { return Err(io::Error::last_os_error().into()); }
        let inherited = unsafe { OwnedFd::from_raw_fd(inherited) };
        let source = inherited.as_raw_fd();
        let spawn = |mut command: Command| {
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(source, 4) < 0 { return Err(io::Error::last_os_error()); }
                    if libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EBADF) {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::syscall(libc::SYS_close_range, 5_u32, u32::MAX, 4_u32) != 0 {
                        for fd in 5..descriptor_limit as RawFd {
                            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EBADF) {
                                return Err(io::Error::last_os_error());
                            }
                        }
                    }
                    Ok(())
                });
            }
            command.spawn()
        };
        let child = match (spawn(command), fallback) {
            (Err(error), Some(fallback)) if error.raw_os_error() == Some(libc::ENOENT) => spawn(fallback),
            (result, _) => result,
        }.context("start AERA worker: runtime is not executable in this recovery")?;
        drop(worker);
        drop(inherited);
        let started = Instant::now();
        Ok(Self {
            channel: host, child, _root: root, plugin,
            started, connected: false, features: 0,
            visible: AeraPage::default(), pending: None, exited: false, error: None,
        })
    }

    fn fd(&self) -> RawFd { self.channel.as_raw_fd() }
    fn send_raw(&self, bytes: &[u8; PACKET_SIZE]) -> Result<()> {
        let count = unsafe { libc::send(self.fd(), bytes.as_ptr().cast(), bytes.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if count < 0 { return Err(io::Error::last_os_error().into()); }
        ensure!(count as usize == PACKET_SIZE, "short AERA response");
        Ok(())
    }
    fn send(&self, kind: u32, request: u32, value: u32, flags: u32, title: &str, text: &str) -> Result<()> {
        self.send_raw(&protocol::encode_host(kind, request, value, flags, title, text))
    }

    pub fn action(&self, id: u32) -> Result<()> {
        ensure!(self.connected && self.visible.buttons.iter().any(|b| b.id == id && !b.disabled), "unknown or disabled AERA action");
        self.send(KIND_ACTION, id, 0, 0, "", "")
    }

    pub fn back(&self) -> Result<()> {
        if let Some(id) = self.visible.back_action { self.action(id)?; }
        Ok(())
    }

    /// Drain queued worker packets without blocking. Returns true when the page changed.
    pub fn poll(&mut self) -> Result<bool> {
        if self.exited { return Ok(false); }
        if !self.connected && self.started.elapsed() > Duration::from_secs(5) {
            bail!("AERA handshake timed out");
        }
        let mut changed = false;
        for _ in 0..64 {
            let mut bytes = [0_u8; PACKET_SIZE];
            let count = unsafe { libc::recv(self.fd(), bytes.as_mut_ptr().cast(), bytes.len(), libc::MSG_DONTWAIT | libc::MSG_TRUNC) };
            if count < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock { break; }
                if e.kind() == io::ErrorKind::Interrupted { continue; }
                return Err(e.into());
            }
            if count == 0 { self.exited = true; return Ok(changed); }
            ensure!(count as usize == PACKET_SIZE, "invalid AERA packet size");
            let packet = RawPacket::decode_worker(&bytes)?;
            if !self.connected {
                ensure!(packet.kind == KIND_HELLO && packet.value >= 1 && packet.value <= packet.flags && packet.value <= PROTOCOL_VERSION && packet.flags >= PROTOCOL_VERSION, "AERA worker did not negotiate protocol 2");
                let base = FEATURE_METRICS | FEATURE_BACK_NAVIGATION;
                let optional = FEATURE_RICH_PRESENTATION;
                self.features = base | if (packet.request_id & 0xFFFF_0000) == FEATURE_REQUEST_MAGIC { packet.request_id & optional } else { 0 };
                self.send(KIND_HELLO_ACK, 0, PROTOCOL_VERSION, self.features, "", "")?;
                self.send(KIND_LIFECYCLE, 0, LIFECYCLE_RESUME, 0, "", "")?;
                self.connected = true;
                self.visible = AeraPage { plugin_id: self.plugin.id.clone(), title: self.plugin.name.clone(), ..Default::default() };
                changed = true;
                continue;
            }
            ensure!(packet.kind != KIND_HELLO, "AERA worker repeated handshake");
            match packet.kind {
                KIND_BEGIN_PAGE => {
                    self.pending = Some(AeraPage {
                        plugin_id: self.plugin.id.clone(), title: packet.title_text()?, body: packet.body_text()?, ..Default::default()
                    });
                }
                KIND_ADD_BUTTON | KIND_ADD_TILE => {
                    let tile = packet.kind == KIND_ADD_TILE;
                    if tile { ensure!(self.features & FEATURE_RICH_PRESENTATION != 0, "AERA tiles not negotiated"); }
                    let icon = if tile { protocol::parse_icon(packet.value).context("invalid AERA icon")? } else { model::AeraIcon::Default };
                    let (style, disabled) = protocol::parse_button_flags(packet.flags).context("invalid AERA button flags")?;
                    let title = packet.title_text()?;
                    let detail = packet.body_text()?;
                    let page = self.pending.as_mut().context("AERA button outside a page")?;
                    ensure!(packet.request_id != 0 && !title.is_empty() && page.buttons.len() < MAX_BUTTONS && !page.buttons.iter().any(|b| b.id == packet.request_id), "AERA button outside API limits");
                    page.buttons.push(AeraButton { id: packet.request_id, title, detail, style, disabled, icon, tile });
                }
                KIND_ADD_SECTION => {
                    let title = packet.title_text()?;
                    let page = self.pending.as_mut().context("AERA section outside a page")?;
                    ensure!(!title.is_empty() && page.rows.iter().filter(|r| matches!(r, AeraRow::Section(_))).count() < MAX_SECTIONS, "AERA section outside API limits");
                    page.rows.push(AeraRow::Section(title));
                }
                KIND_ADD_METRIC | KIND_ADD_PROGRESS => {
                    let progress = packet.kind == KIND_ADD_PROGRESS;
                    let tone = protocol::parse_metric_tone(packet.flags).context("invalid AERA metric flags")?;
                    let title = packet.title_text()?;
                    let text = packet.body_text()?;
                    let page = self.pending.as_mut().context("AERA metric outside a page")?;
                    ensure!(packet.request_id != 0 && !title.is_empty() && page.rows.iter().filter(|r| !matches!(r, AeraRow::Section(_))).count() < MAX_METRICS && !row_id_exists(&page.rows, packet.request_id), "AERA metric outside API limits");
                    if progress {
                        ensure!(self.features & FEATURE_RICH_PRESENTATION != 0 && packet.value <= 10_000, "invalid AERA progress row");
                        page.rows.push(AeraRow::Progress { id: packet.request_id, title, detail: text, progress: packet.value, tone });
                    } else {
                        page.rows.push(AeraRow::Metric { id: packet.request_id, title, value: text, tone });
                    }
                }
                KIND_UPDATE_METRIC | KIND_UPDATE_PROGRESS => {
                    let progress = packet.kind == KIND_UPDATE_PROGRESS;
                    ensure!(self.pending.is_none() && packet.request_id != 0, "invalid AERA metric update");
                    let tone = protocol::parse_metric_tone(packet.flags).context("invalid AERA metric flags")?;
                    let text = packet.body_text()?;
                    let mut found = false;
                    for row in &mut self.visible.rows {
                        match row {
                            AeraRow::Metric { id, value, tone: t, .. } if !progress && *id == packet.request_id => { *value = text.clone(); *t = tone; found = true; break; }
                            AeraRow::Progress { id, detail, progress: p, tone: t, .. } if progress && *id == packet.request_id => { *detail = text.clone(); *p = packet.value; *t = tone; found = true; break; }
                            _ => {}
                        }
                    }
                    ensure!(found, "AERA update refers to an unknown row");
                    changed = true;
                }
                KIND_SET_BACK_ACTION => {
                    self.pending.as_mut().context("AERA back action outside a page")?.back_action = Some(packet.request_id);
                }
                KIND_SET_PAGE_LAYOUT => {
                    let readable = self.features & FEATURE_READABLE_PRESENTATION != 0;
                    self.pending.as_mut().context("AERA layout outside a page")?.layout = protocol::parse_layout(packet.value, readable).context("unsupported AERA page layout")?;
                }
                KIND_COMMIT_PAGE => {
                    let page = self.pending.take().context("AERA commit without begin page")?;
                    ensure!(page.back_action.is_none_or(|id| page.buttons.iter().any(|b| b.id == id && !b.disabled)), "AERA back action is not an enabled button");
                    self.visible = page;
                    changed = true;
                }
                KIND_SET_STATUS => { self.visible.status = packet.body_text()?; changed = true; }
                KIND_CLOSE => { self.exited = true; return Ok(changed); }
                KIND_REQUEST_OPERATION => {
                    self.send(KIND_OPERATION_RESULT, packet.request_id, 0, 0, "", "This K90 host does not provide recovery operations to third-party plugins.")?;
                    changed = true;
                }
                KIND_SET_BACKGROUND => {
                    self.send(KIND_BACKGROUND_RESULT, packet.request_id, 0, 0, "", "Background sessions are not supported by this host.")?;
                }
                KIND_OPEN_DESKTOP => {
                    self.send(KIND_DESKTOP_READY, packet.request_id, 0, 0, "", "Desktop mode is not supported by this host.")?;
                }
                KIND_REVIEW_PACKAGE => { self.visible.status = "Package installation is not supported by this host.".into(); changed = true; }
                _ => bail!("AERA plugin requested an unsupported host feature ({})", packet.kind),
            }
        }
        if let Ok(Some(status)) = self.child.try_wait() {
            self.exited = true;
            if self.error.is_none() && !self.visible.title.is_empty() {
                self.error = Some(format!("AERA worker exited: {status}"));
            }
        }
        Ok(changed)
    }

    pub fn page(&self) -> AeraPage {
        let mut page = self.visible.clone();
        page.plugin_id = self.plugin.id.clone();
        page
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.connected {
            let _ = self.send(KIND_LIFECYCLE, 0, LIFECYCLE_STOP, 0, "", "");
            let _ = self.send(KIND_CLOSE, 0, 0, 0, "", "");
        }
        let _ = self.child.try_wait();
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

fn row_id_exists(rows: &[AeraRow], id: u32) -> bool {
    rows.iter().any(|r| match r {
        AeraRow::Metric { id: x, .. } | AeraRow::Progress { id: x, .. } | AeraRow::TextInput { id: x, .. } => *x == id,
        _ => false,
    })
}

thread_local! {
    static ACTIVE: RefCell<Option<Session>> = RefCell::new(None);
}

pub fn scan() -> Ui {
    let dir = plugin_dir();
    let mut ui = Ui::default();
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => { ui.error = Some(format!("插件目录不存在：{}", dir.display())); return ui; }
        Err(e) => { ui.error = Some(format!("无法读取插件目录：{e}")); return ui; }
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("aerap"))).collect();
    paths.sort();
    let mut rejected = 0;
    for path in paths.into_iter().take(32) {
        match Package::open(&path, true) {
            Ok(p) => ui.plugins.push(p.plugin),
            Err(_) => rejected += 1,
        }
    }
    if rejected > 0 { ui.error = Some(format!("有 {rejected} 个文件不是受支持的 AERA Host API 2 插件。")); }
    ui
}

pub fn launch(index: usize, locale: &str) -> std::result::Result<(), String> {
    let ui = scan();
    let plugin = ui.plugins.get(index).ok_or_else(|| "插件不存在".to_string())?.clone();
    let dir = plugin_dir();
    let path = fs::read_dir(&dir).ok().into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("aerap")))
        .find(|p| Package::open(p, true).is_ok_and(|x| x.plugin.id == plugin.id))
        .ok_or_else(|| "找不到插件文件".to_string())?;
    let package = Package::open(&path, true).map_err(|e| format!("{e:#}"))?;
    stop();
    let mut session = Session::start(package, locale).map_err(|e| format!("{e:#}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match session.poll() {
            Ok(_) => if session.connected { break; },
            Err(e) => return Err(format!("{e:#}")),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !session.connected { return Err("插件启动超时（未完成 AERA Host API 2 握手）".into()); }
    ACTIVE.with(|a| *a.borrow_mut() = Some(session));
    Ok(())
}

pub fn stop() {
    ACTIVE.with(|a| { a.borrow_mut().take(); });
}

pub fn pump(timeout: Duration) -> Option<AeraPage> {
    let mut update = None;
    ACTIVE.with(|a| {
        if let Some(session) = a.borrow_mut().as_mut() {
            let deadline = Instant::now() + timeout;
            loop {
                match session.poll() {
                    Ok(changed) => { if changed { update = Some(session.page()); } }
                    Err(e) => { session.error = Some(format!("{e:#}")); session.exited = true; update = Some(session.page()); }
                }
                if update.is_some() || Instant::now() >= deadline { break; }
                std::thread::sleep(Duration::from_millis(12));
            }
        }
    });
    update
}

pub fn send_action(id: u32) -> std::result::Result<(), String> {
    ACTIVE.with(|a| {
        let borrow = a.borrow();
        let s = borrow.as_ref().ok_or_else(|| "没有运行中的插件".to_string())?;
        s.action(id).map_err(|e| format!("{e:#}"))
    })
}

pub fn send_back() -> std::result::Result<bool, String> {
    ACTIVE.with(|a| {
        let borrow = a.borrow();
        let Some(s) = borrow.as_ref() else { return Ok(false) };
        if s.page().back_action.is_some() { s.back().map_err(|e| format!("{e:#}"))?; Ok(true) } else { Ok(false) }
    })
}

pub fn current_page() -> Option<AeraPage> {
    ACTIVE.with(|a| a.borrow().as_ref().map(|s| s.page()))
}

pub fn status() -> (bool, Option<String>) {
    ACTIVE.with(|a| {
        let borrow = a.borrow();
        match borrow.as_ref() {
            Some(s) => (s.exited, s.error.clone()),
            None => (true, None),
        }
    })
}
