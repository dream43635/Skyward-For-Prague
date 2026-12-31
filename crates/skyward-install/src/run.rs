//! The installer: a thread that installs one package, telling the screen
//! how it goes, or serves `adb rescue` command after command. A package
//! from the computer comes over USB, taken over for sideload or rescue and
//! handed back to adb after; a file on the phone is read where it is, and
//! a package the system left on a partition through the map of its blocks.

use crate::adb::{self, Connection, Offer, Service};
use crate::asked::Asked;
use crate::blockmap::BlockMap;
use crate::ffs::{Endpoints, Shared, Usb};
use crate::fuse::{self, Fault, LocalFile, Mount};
use crate::image::{self, Image, ImageKind, Layout, Place, Target};
use crate::keep::Kept;
use crate::ota::{self, Log, Status};
use crate::package::{self, Build, Package, Phone, Update};
use crate::script::{self, Bar, Request};
use crate::signature::{self, Verdict};
use crate::{BundleSlots, Command, Event, Failure, Options, Outcome, Reflash, Refusal, Stage, ENGINE_LOG, SCRIPT_LOG};
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use skyward_sys::worker::{Teller, Worker};
use skyward_sys::{kmsg, prop};
use skyward_vab::{Slot, SlotMaps, SnapshotState};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use zip::ZipArchive;

/// What runs right before update_engine or an install script starts
/// writing. Either may write over the installed system's partitions, so
/// whatever still runs from them has to move off first.
pub type Detach = Box<dyn FnOnce() -> Result<()> + Send>;

const METADATA: &str = "/metadata";
const DATA: &str = "/data";

/// Where a zip's install script is put to run, as Android's recovery puts
/// it, and the version of the interface the script is told it runs under.
const BINARY: &str = "/tmp/update-binary";
const API_VERSION: &str = "3";
const RETRY: &str = "retry";

/// Scripts written for other recoveries start with the shell they find
/// here, and look for programs where those recoveries keep them.
const SBIN_SHELL: &str = "/sbin/sh";
const SHELL: &str = "/system/bin/sh";
const SCRIPT_PATH: &str = "/sbin:/system/bin:/system/xbin";

/// How long what an install script leaves running may keep its output open
/// once the script has ended, before it is ended too; and after that, how
/// long its output is waited on before it is let go.
const LINGER: Duration = Duration::from_secs(1);

/// The most often progress is told.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

pub struct Installer {
    commands: Sender<Command>,
    shared: Arc<Shared>,
    /// The screen lets it go once it has finished.
    worker: Worker<Event>,
}

impl Installer {
    /// Take USB over and wait for `adb sideload`, from a thread of its own.
    /// `detach` runs before an update package or an install script writes;
    /// `options` say what else the install does.
    pub fn start(detach: Detach, options: Options) -> Result<Installer> {
        Installer::spawn(Origin::Computer, detach, options, run)
    }

    /// Install the file at `path`, from a thread of its own; `detach` and
    /// `options` as for [`Installer::start`].
    pub fn open(path: PathBuf, detach: Detach, options: Options) -> Result<Installer> {
        Installer::spawn(Origin::File, detach, options, move |ctx| run_file(ctx, &path))
    }

    /// Install the package the system asked for, from a thread of its own,
    /// with no one at the screen to agree to it: an update package or a zip
    /// with an install script, as Android's own recovery installs one.
    /// `retry` when the install started before and a restart cut it off;
    /// `detach` and `options` as for [`Installer::start`].
    pub fn asked(package: Asked, retry: bool, detach: Detach, options: Options) -> Result<Installer> {
        Installer::spawn(Origin::Asked { retry }, detach, options, move |ctx| match &package {
            Asked::File(path) => run_file(ctx, path),
            Asked::Mapped(map) => run_mapped(ctx, map),
        })
    }

    /// Take USB over and wait for `adb rescue`, from a thread of its own:
    /// packages it sends are installed as for [`Installer::start`], what
    /// the phone is is answered, and erasing all user data is asked of the
    /// screen with [`Event::Wipe`]. The computer stays on for command after
    /// command, until it asks the phone to leave or the screen cancels.
    pub fn rescue(detach: Detach, options: Options) -> Result<Installer> {
        Installer::spawn(Origin::Computer, detach, options, rescue)
    }

    fn spawn(
        origin: Origin,
        detach: Detach,
        options: Options,
        work: impl FnOnce(&mut Context) -> Outcome + Send + 'static,
    ) -> Result<Installer> {
        let (commands, command_rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let theirs = shared.clone();
        let worker = Worker::start("installer", move |events| {
            let mut ctx = Context { events, commands: command_rx, shared: theirs, detach: Some(detach), options, origin };
            let outcome = work(&mut ctx);
            let _ = kmsg(&format!("install: {outcome:?}"));
            ctx.send(Event::Finished(outcome));
        })?;
        Ok(Installer { commands, shared, worker })
    }

    /// Readable while events wait.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// The events since the last call.
    pub fn events(&self) -> Vec<Event> {
        self.worker.events()
    }

    /// Write the image the installer holds to `partition` in `slots`.
    pub fn flash(&self, partition: String, slots: Vec<Slot>) {
        // Only a finished installer stops listening, and then there is
        // nothing left to write.
        let _ = self.commands.send(Command::Flash { partition, slots });
    }

    /// Write the images picked from the bundle the installer holds, each to
    /// its own partition, using these slots where a partition comes in two.
    pub fn flash_bundle(&self, entries: Vec<String>, slots: BundleSlots) {
        let _ = self.commands.send(Command::FlashBundle { entries, slots });
    }

    /// Install the update the installer holds.
    pub fn install(&self) {
        let _ = self.commands.send(Command::Install);
    }

    /// Install the system the installer holds with a root of `size` bytes.
    pub fn install_system(&self, size: u64) {
        let _ = self.commands.send(Command::InstallSystem { size });
    }

    /// Tell rescue whether the user data the computer asked to be erased
    /// was.
    pub fn wiped(&self, erased: bool) {
        let _ = self.commands.send(Command::Wiped(erased));
    }

    /// Stop waiting for the computer, for where an image goes, or for an
    /// update to be agreed to.
    pub fn cancel(&self) -> Result<()> {
        let _ = self.commands.send(Command::Cancel);
        if self.shared.cancel() {
            // A read the computer never answers ends when the function goes
            // away.
            skyward_sys::set_prop("sys.usb.config", "none")?;
        }
        Ok(())
    }
}

/// Where the package comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// The computer, with `adb sideload` or `adb rescue`.
    Computer,
    /// A file on the phone.
    File,
    /// The system, which asked before the recovery started for a package
    /// on the phone to be installed; `retry` when the install started
    /// before and a restart cut it off.
    Asked { retry: bool },
}

struct Context {
    events: Teller<Event>,
    commands: Receiver<Command>,
    shared: Arc<Shared>,
    detach: Option<Detach>,
    options: Options,
    origin: Origin,
}

impl Context {
    fn send(&self, event: Event) {
        self.events.tell(event);
    }
}

fn run(ctx: &mut Context) -> Outcome {
    let (usb, endpoints) = match Usb::open(ctx.shared.clone()) {
        Ok(usb) => usb,
        Err(e) => return failed(e.context("set USB up for sideload")),
    };
    ctx.send(Event::Waiting);
    let mut conn = Connection::new(endpoints, banner(adb::SIDELOAD));
    ctx.shared.accepting(true);
    let accepted = conn.accept();
    ctx.shared.accepting(false);
    let (outcome, conn) = match accepted {
        // Cancelled as the computer started sending.
        Ok(_) if ctx.shared.cancelled() => {
            finish(&mut conn, adb::DONE);
            (Outcome::Cancelled, conn)
        }
        Ok(offer) => receive(ctx, conn, offer, false),
        Err(adb::Error::Interrupted) => (Outcome::Cancelled, conn),
        Err(adb::Error::OldHost) => (Outcome::Refused(Refusal::OldHost), conn),
        Err(e) => (failed(anyhow!(e).context("wait for adb sideload")), conn),
    };
    if let Err(e) = usb.close(conn.into_link()) {
        let _ = kmsg(&format!("install: USB not handed back to adb: {e:#}"));
    }
    // Cancelling while the transfer starts cuts it off.
    if ctx.shared.cancelled() && matches!(outcome, Outcome::Failed(_)) {
        return Outcome::Cancelled;
    }
    outcome
}

/// What installing came to while the package was still served.
enum Done {
    Decided(Outcome),
    /// update_engine failed with this code.
    Engine(i32),
    /// The install script ended with this status; `wipe_cache` when it
    /// asked for the cache partition to be erased after.
    Script { code: i32, wipe_cache: bool },
    Error(anyhow::Error),
}

/// Install the package the computer offers. `rescue` tells the computer
/// how the install went, as rescue does, where sideload only says the
/// package was read.
fn receive(ctx: &mut Context, mut conn: Connection<Endpoints>, offer: Offer, rescue: bool) -> (Outcome, Connection<Endpoints>) {
    let _ = kmsg(&format!("install: {} bytes offered in blocks of {}", offer.size, offer.block_size));
    let ending = |outcome: &Outcome| match (rescue, outcome) {
        (true, Outcome::Installed { .. } | Outcome::Flashed { .. } | Outcome::Ran { .. } | Outcome::SystemInstalled { .. }) | (false, _) => adb::DONE,
        (true, _) => adb::FAILED,
    };
    if let Err(e) = offer.check() {
        let outcome = failed(anyhow!(e));
        finish(&mut conn, ending(&outcome));
        return (outcome, conn);
    }
    ctx.send(Event::Checking { size: offer.size });
    let mounted = match fuse::mount(offer) {
        Ok(mounted) => mounted,
        Err(e) => {
            let outcome = failed(e);
            finish(&mut conn, ending(&outcome));
            return (outcome, conn);
        }
    };
    let mount = mounted.serve(conn);
    let done = install(ctx, &mount, offer.size, None).unwrap_or_else(Done::Error);
    let (mut conn, served) = mount.unmount();
    let outcome = conclude(done, served, ctx.origin);
    finish(&mut conn, ending(&outcome));
    (outcome, conn)
}

/// Install the file at `path`, read where it is.
fn run_file(ctx: &mut Context, path: &Path) -> Outcome {
    let (file, offer) = match LocalFile::open(path) {
        Ok(opened) => opened,
        Err(e) => return Outcome::Failed(Failure::Unreadable(format!("{e:#}"))),
    };
    let _ = kmsg(&format!("install: {}, {} bytes", path.display(), offer.size));
    serve_local(ctx, file, offer, path, path.file_name().and_then(|name| name.to_str()))
}

/// Install the package the system left on a partition, read through the
/// map of its blocks at `map`.
fn run_mapped(ctx: &mut Context, map: &Path) -> Outcome {
    let (blocks, offer) = match BlockMap::read(map).and_then(|m| m.open()) {
        Ok(opened) => opened,
        Err(e) => return Outcome::Failed(Failure::Unreadable(format!("{e:#}"))),
    };
    let _ = kmsg(&format!("install: the package {} maps, {} bytes", map.display(), offer.size));
    serve_local(ctx, blocks, offer, map, None)
}

/// Serve a package the phone holds, which `path` names, and install it;
/// `file_name` is the name of its file, where it lies in one of its own.
fn serve_local<S: fuse::Source + Send + 'static>(ctx: &mut Context, source: S, offer: Offer, path: &Path, file_name: Option<&str>) -> Outcome {
    if offer.size == 0 {
        return Outcome::Refused(Refusal::Unknown);
    }
    if let Err(e) = offer.check() {
        return failed(anyhow!(e).context(format!("serve {}", path.display())));
    }
    ctx.send(Event::Checking { size: offer.size });
    let mounted = match fuse::mount(offer) {
        Ok(mounted) => mounted,
        Err(e) => return failed(e),
    };
    let mount = mounted.serve(source);
    let done = install(ctx, &mount, offer.size, file_name).unwrap_or_else(Done::Error);
    let (_, served) = mount.unmount();
    conclude(done, served, ctx.origin)
}

/// Tell the computer the package has been read, so `adb sideload` ends; in
/// rescue, how installing it went.
fn finish(conn: &mut Connection<Endpoints>, message: &[u8; 8]) {
    if let Err(e) = conn.finish_with(message) {
        let _ = kmsg(&format!("install: the computer did not take the end of the transfer: {e}"));
    }
}

/// Serve `adb rescue` until the computer asks the phone to leave, the cable
/// is pulled for good, or the screen cancels: each command is carried out
/// and answered, and the screen hears how each install ended. Gives how
/// the last install ended, or that none was made.
fn rescue(ctx: &mut Context) -> Outcome {
    let (usb, endpoints) = match Usb::open(ctx.shared.clone()) {
        Ok(usb) => usb,
        Err(e) => return failed(e.context("set USB up for rescue")),
    };
    ctx.send(Event::Waiting);
    let mut conn = Connection::new(endpoints, banner(adb::RESCUE));
    let mut last = Outcome::Cancelled;
    let ended = loop {
        ctx.shared.accepting(true);
        let accepted = conn.accept_service();
        ctx.shared.accepting(false);
        let (service, remote) = match accepted {
            Ok(opened) => opened,
            Err(adb::Error::Interrupted) => break Ok(()),
            Err(e) => break Err(anyhow!(e).context("wait for adb rescue")),
        };
        let _ = kmsg(&format!("rescue: the computer asks for {service:?}"));
        let served = match service {
            Service::RescueInstall(offer) => match conn.take(remote) {
                Ok(()) => {
                    let (outcome, back) = receive(ctx, conn, offer, true);
                    conn = back;
                    ctx.send(Event::Done(outcome.clone()));
                    last = outcome;
                    // The screen may have left the page meanwhile.
                    if ctx.shared.cancelled() {
                        break Ok(());
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Service::RescueGetprop(name) => conn.take(remote).and_then(|()| conn.answer(rescue_answer(&name).as_bytes())),
            Service::RescueWipe { target, size } if target == "userdata" => {
                ctx.send(Event::Wipe);
                let erased = match ctx.commands.recv() {
                    Ok(Command::Wiped(erased)) => erased,
                    Ok(Command::Cancel) | Err(_) => break Ok(()),
                    Ok(other) => break Err(anyhow!("rescue waiting for user data to be erased was told {other:?}")),
                };
                conn.take(remote).and_then(|()| conn.answer(&adb::rescue_wiped(erased, size)))
            }
            Service::Reboot(target) => {
                // Taken and closed at once, as the phone leaves.
                if let Err(e) = conn.take(remote).and_then(|()| conn.end()) {
                    let _ = kmsg(&format!("rescue: the computer's reboot was not answered: {e}"));
                }
                ctx.send(Event::Reboot(target));
                break Ok(());
            }
            // What rescue does not serve is refused, as minadbd refuses it.
            _ => conn.send(&adb::Packet::new(adb::CLSE, 0, remote, [])),
        };
        if let Err(e) = served {
            let _ = kmsg(&format!("rescue: the computer went away mid-command: {e}"));
        }
    };
    if let Err(e) = usb.close(conn.into_link()) {
        let _ = kmsg(&format!("rescue: USB not handed back to adb: {e:#}"));
    }
    match ended {
        Ok(()) => last,
        Err(e) => failed(e),
    }
}

/// What rescue answers for `name`: the phone's properties it may give, and
/// its charge.
fn rescue_answer(name: &str) -> String {
    adb::rescue_getprop(name, |key| match key {
        adb::BATTERY_LEVEL => skyward_info::battery_now().ok().flatten().map(|b| b.level.to_string()),
        key => prop(key),
    })
}

/// The outcome, given how serving the package went: a package that stopped
/// being readable explains whatever failed after.
fn conclude(done: Done, served: Result<Option<Fault>>, origin: Origin) -> Outcome {
    match (done, served) {
        (Done::Decided(outcome), served) => {
            if let Err(e) = served {
                let _ = kmsg(&format!("install: after the package was read: {e:#}"));
            }
            outcome
        }
        // A script that ended well read what it needed, whatever it tried
        // to read past.
        (Done::Script { code: 0, wipe_cache }, served) => {
            if !matches!(served, Ok(None)) {
                let _ = kmsg(&format!("install: the package stopped being readable while the script ran: {served:?}"));
            }
            Outcome::Ran { wipe_cache }
        }
        (_, Err(e)) => failed(e.context("serve the package")),
        (_, Ok(Some(Fault::Transfer(why)))) => Outcome::Failed(match origin {
            Origin::Computer => Failure::Disconnected,
            Origin::File | Origin::Asked { .. } => Failure::Unreadable(why),
        }),
        (_, Ok(Some(Fault::Changed(_)))) => Outcome::Failed(Failure::Changed),
        (Done::Engine(code), Ok(None)) => Outcome::Failed(Failure::Engine(code)),
        (Done::Script { code, .. }, Ok(None)) => Outcome::Failed(Failure::Script(code)),
        (Done::Error(e), Ok(None)) => failed(e),
    }
}

/// Install the package being served, `size` bytes; `file_name` is the name
/// of its file, where it is one on the phone.
fn install<S>(ctx: &mut Context, mount: &Mount<S>, size: u64, file_name: Option<&str>) -> Result<Done> {
    let file = File::open(fuse::PACKAGE).context("open the package")?;
    let package = package::identify(BufReader::with_capacity(1 << 16, file))?;
    let _ = kmsg(&format!("install: {}", describe(&package)));
    match package {
        // A package chosen on the screen is flashed partition by partition,
        // with the ones the user picked. One the system asked for, and a
        // sideload, still go through the official update engine.
        Package::Update(update) if matches!(ctx.origin, Origin::File) => flash_payload(ctx, mount, &update),
        Package::Update(update) => update_system(ctx, mount, &update),
        // The system asks for packages that install themselves, as Android's
        // own recovery takes nothing else; an image needs someone to say
        // where it goes.
        Package::Image(image) if matches!(ctx.origin, Origin::Asked { .. }) => Ok(Done::Decided(Outcome::Refused(match image.kind {
            ImageKind::Other => Refusal::Unknown,
            _ => Refusal::Image,
        }))),
        Package::Image(image) => flash_image(ctx, &image, file_name),
        Package::Bundle(bundle) => flash_bundle(ctx, &bundle.images),
        Package::Zhuimeng(report) => flash_zhuimeng(ctx, &report),
        Package::Script => run_script(ctx, size),
        Package::System(contents) => install_system(ctx, &contents),
        Package::Unknown => Ok(Done::Decided(Outcome::Refused(Refusal::Unknown))),
    }
}

/// Install the system in the package beside the installed one, once the
/// user has picked how much room its root takes: its root goes into the
/// data partition, which has to be open, and nothing of the installed
/// system is written.
fn install_system(ctx: &Context, contents: &skyward_systems::package::Contents) -> Result<Done> {
    let refused = |r| Ok(Done::Decided(Outcome::Refused(r)));
    if matches!(ctx.origin, Origin::Asked { .. }) {
        return refused(Refusal::SystemAsked);
    }
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return refused(refusal);
    }
    let state = skyward_vab::snapshot_state()?;
    if state != SnapshotState::None {
        return refused(Refusal::Pending(state));
    }
    if !skyward_block::mount::is_mount_point(Path::new(DATA))? {
        return refused(Refusal::DataClosed);
    }
    if let Some(other) = skyward_systems::install::state()?.system {
        return refused(Refusal::SystemInstalled(other.name));
    }
    let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
    let room = skyward_systems::install::room_now(slot)?;
    let sizes = skyward_systems::install::sizes(contents.least(), room);
    if sizes.is_empty() {
        return refused(Refusal::NoRoom { least: contents.least(), room });
    }
    // The screen may have left the page before it heard the package came.
    if ctx.shared.cancelled() {
        return Ok(Done::Decided(Outcome::Cancelled));
    }
    let name = contents.manifest.name.clone();
    ctx.send(Event::System { name: name.clone(), version: contents.manifest.version.clone(), sizes: sizes.clone() });
    let size = match ctx.commands.recv() {
        Ok(Command::InstallSystem { size }) => size,
        Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
        Ok(other) => bail!("a system waiting for its size was told {other:?}"),
    };
    ensure!(sizes.contains(&size), "{size} bytes is not among the sizes offered, {sizes:?}");
    let program = Path::new("/").join(skyward_config::ramdisk::SYSTEM_INIT);
    let program = fs::read(&program).with_context(|| format!("read {}", program.display()))?;
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(1 << 20, File::open(fuse::PACKAGE).context("open the package")?)).context("read the package")?;
    let mut told: Option<Instant> = None;
    skyward_systems::install::install(&mut zip, contents, size, &program, slot, &mut |step| {
        let stage = match step {
            skyward_systems::install::Step::Allocating { done, total } => Stage::Allocating { done, total },
            skyward_systems::install::Step::Writing { done, total } => Stage::Root { done, total },
            skyward_systems::install::Step::Finishing => Stage::Storing,
        };
        let last = matches!(stage, Stage::Storing) || matches!(stage, Stage::Allocating { done, total } | Stage::Root { done, total } if done == total);
        if last || told.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            ctx.send(Event::Progress(stage));
            told = Some(Instant::now());
        }
    })?;
    let _ = kmsg(&format!("install: {name} installed beside the installed system, with {size} bytes for its root"));
    Ok(Done::Decided(Outcome::SystemInstalled { name }))
}

/// Whether the install waits for the user to agree before it writes. A
/// file a single tap picked always does, and so does an update from the
/// computer that erases all user data; what the system asked for it agreed
/// to itself, as with Android's own recovery.
fn waits(origin: Origin, wipe: bool) -> bool {
    match origin {
        Origin::File => true,
        Origin::Computer => wipe,
        Origin::Asked { .. } => false,
    }
}

/// Why there is too little charge to install, if there is: an install the
/// system asked for that a restart cut off goes on whatever the charge, as
/// Android's own recovery has it, the charge having been enough to start.
fn short_of_charge(origin: Origin) -> Result<Option<Refusal>> {
    match origin {
        Origin::Asked { retry: true } => Ok(None),
        _ => battery(),
    }
}

/// Put the installed system's boot set back into the boot partitions where
/// the second system's is, before anything writes them: Skyward is the only
/// one to write over the boot set it keeps track of, so that it never puts
/// back one older than what is there.
fn installed_boot_set() -> Result<()> {
    if skyward_systems::install::ensure_installed().context("put the installed system's boot set back")? {
        let _ = kmsg("install: the installed system's boot set went back into the boot partitions first");
    }
    Ok(())
}

/// Move off the installed system before the first write, where nothing has
/// yet: rescue may install one package after another.
fn detach_once(ctx: &mut Context) -> Result<()> {
    match ctx.detach.take() {
        Some(detach) => detach().context("move off the installed system"),
        None => Ok(()),
    }
}

fn describe(package: &Package) -> String {
    match package {
        Package::Update(u) => format!("an update to {}", u.version().unwrap_or("an unnamed version")),
        Package::Image(image) if image.layout.sparse => format!("a sparse image of {:?}, {} bytes in its partition", image.kind, image.layout.size),
        Package::Image(image) => format!("an image of {:?}", image.kind),
        Package::Bundle(bundle) => format!("a zip of {} partition images", bundle.images.len()),
        Package::Zhuimeng(report) if report.whole_super.is_some() => format!(
            "a ZhuiMeng image pack: {} ordinary images, unreadable logical partitions, whole compressed super fallback, {} root alternatives",
            report.images.len(),
            report.alternatives.len()
        ),
        Package::Zhuimeng(report) => format!(
            "a ZhuiMeng image pack: {} ordinary images, {} logical partitions in compressed super, {} root alternatives",
            report.images.len(),
            report.logical.len(),
            report.alternatives.len()
        ),
        Package::Script => "a zip with an install script".into(),
        Package::System(c) => format!("the system {} {}, to install beside the installed one", c.manifest.name, c.manifest.version),
        Package::Unknown => "a file of no known kind".into(),
    }
}

fn update_system<S>(ctx: &mut Context, mount: &Mount<S>, update: &Update) -> Result<Done> {
    let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
    if let Err(refusal) = package::check(update, &phone(slot)?) {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    let state = skyward_vab::snapshot_state()?;
    if state != SnapshotState::None {
        return Ok(Done::Decided(Outcome::Refused(Refusal::Pending(state))));
    }
    // The screen may have left the page before it heard the package came.
    if ctx.shared.cancelled() {
        return Ok(Done::Decided(Outcome::Cancelled));
    }
    let version = update.version().map(str::to_string);
    let wipe = update.wipes();
    if waits(ctx.origin, wipe) {
        ctx.send(Event::Ready { version: version.clone(), wipe });
        match ctx.commands.recv() {
            Ok(Command::Install) => {}
            Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
            Ok(other) => bail!("an update waiting to be agreed to was told {other:?}"),
        }
    }
    ctx.send(Event::Installing { version });
    let kept = hold(ctx, slot)?;
    installed_boot_set()?;
    detach_once(ctx)?;
    // update_engine mounts /metadata itself, as in the stock recovery, keeps
    // the update's state there, and unmounts it when done. The recovery
    // reads the state from it read-only again afterwards.
    let metadata = Path::new(METADATA);
    if skyward_block::mount::is_mount_point(metadata)? {
        skyward_block::mount::umount(metadata)?;
    }
    let code = apply(ctx, mount, update);
    if let Err(e) = remount_metadata() {
        let _ = kmsg(&format!("install: /metadata not mounted again: {e:#}"));
    }
    Ok(match code? {
        0 => {
            if let Some(kept) = &kept {
                reflash(ctx, kept, Ok(slot.other()));
            }
            Done::Decided(Outcome::Installed { slot: slot.other(), wipe })
        }
        code => Done::Engine(code),
    })
}

/// This recovery, held before an install writes, when the screen asked to
/// keep it in the recovery partitions; none when it was started without
/// being flashed.
fn hold(ctx: &Context, current: Slot) -> Result<Option<Kept>> {
    if !ctx.options.keep {
        return Ok(None);
    }
    let kept = Kept::hold(Path::new(skyward_block::BY_NAME), current).context("hold this recovery from its partition")?;
    if kept.is_none() {
        let _ = kmsg("install: the recovery partition does not hold Skyward, so there is none to keep");
    }
    Ok(kept)
}

/// Write this recovery back into the recovery partitions the install wrote
/// over and into that of `next`, the slot that starts next, telling the
/// screen how far it is and then how it went.
fn reflash(ctx: &Context, kept: &Kept, next: Result<Slot>) {
    let slots = match next.and_then(|next| kept.wanted(next)) {
        Ok(slots) if slots.is_empty() => return,
        Ok(slots) => slots,
        Err(e) => return ctx.send(Event::Reflashed(Reflash::Failed(format!("{e:#}")))),
    };
    let mut told: Option<Instant> = None;
    let written = kept.write(&slots, &mut |done, total| {
        if done == total || told.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            ctx.send(Event::Progress(Stage::Reflashing { done, total }));
            told = Some(Instant::now());
        }
    });
    let _ = kmsg(&format!("install: this recovery written back to {slots:?}: {written:?}"));
    ctx.send(Event::Reflashed(match written {
        Ok(()) => Reflash::Written(slots),
        Err(e) => Reflash::Failed(format!("{e:#}")),
    }));
}

fn remount_metadata() -> Result<()> {
    let metadata = Path::new(METADATA);
    if !skyward_block::mount::is_mount_point(metadata)? {
        skyward_block::mount::mount_ro(&Path::new(skyward_block::BY_NAME).join("metadata"), metadata)?;
    }
    Ok(())
}

/// The phone, and the system on it as its mounted partitions tell.
fn phone(slot: Slot) -> Result<Phone> {
    let props = skyward_info::installed_props(slot)?;
    let installed = match (props.get("ro.build.date.utc"), props.get("ro.build.version.security_patch")) {
        (Some(time), Some(patch)) => Some(Build {
            timestamp: time.parse().with_context(|| format!("ro.build.date.utc {time:?}"))?,
            security_patch: patch.clone(),
        }),
        _ => None,
    };
    Ok(Phone {
        device: prop("ro.product.device").context("ro.product.device is unset")?,
        serial: prop("ro.serialno").unwrap_or_default(),
        installed,
    })
}

/// Why there is too little charge to install, if there is.
fn battery() -> Result<Option<Refusal>> {
    Ok(crate::low_charge_now()?.map(|low| Refusal::Battery { level: low.level, charging: low.charging }))
}

/// A line update_engine wrote that matters here.
enum Line {
    Status(Status),
    Log(Log),
}

/// Run update_engine on the package, telling the screen how far it is,
/// and give its exit code.
fn apply<S>(ctx: &Context, mount: &Mount<S>, update: &Update) -> Result<i32> {
    // How far the program is in writing the system is how much of the
    // payload it has read, followed from before it starts so that none of
    // its reads is missed.
    mount.follow(update.payload_offset, update.payload_size);
    let (status_read, status_write) = pipe()?;
    let status_fd = status_write.as_raw_fd();
    let mut command = std::process::Command::new(ota::PROGRAM);
    command
        .args(ota::arguments(fuse::PACKAGE, update, status_fd))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // The program keeps its end of the status pipe across exec.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(status_fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().with_context(|| format!("start {}", ota::PROGRAM))?;
    drop(status_write);
    let stderr = child.stderr.take().expect("stderr is piped");
    let mut log = File::create(ENGINE_LOG).with_context(|| format!("create {ENGINE_LOG}"))?;

    let (tx, rx) = mpsc::channel();
    let status_tx = tx.clone();
    let status = thread::spawn(move || {
        lines(File::from(status_read), |line| {
            if let Some(s) = ota::status(line) {
                let _ = status_tx.send(Line::Status(s));
            }
            Ok(())
        })
    });
    let logged = thread::spawn(move || {
        lines(stderr, |line| {
            if let Some(l) = ota::log(line) {
                let _ = tx.send(Line::Log(l));
            }
            writeln!(log, "{line}")
        })
    });

    let total = update.payload_size;
    let mut stage = Stage::Writing { done: 0, total };
    ctx.send(Event::Progress(stage.clone()));
    let mut told = Instant::now();
    let (mut partitions, mut verifying, mut finishing, mut error) = (0, None, false, None);
    loop {
        match rx.recv_timeout(PROGRESS_EVERY) {
            Ok(Line::Status(Status::Step(step))) => finishing = step == 2,
            Ok(Line::Status(Status::Error(code))) => error = Some(code),
            Ok(Line::Log(Log::Partition(_))) => partitions += 1,
            Ok(Line::Log(Log::Overwriting)) => ctx.send(Event::Overwriting),
            Ok(Line::Log(Log::Hashing { index, partition })) => verifying = Some((index, partition)),
            Err(RecvTimeoutError::Timeout) => {}
            // Both outputs closed: the program has ended.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = if finishing {
            Stage::Finishing
        } else if let Some((index, partition)) = &verifying {
            Stage::Verifying { index: *index, count: partitions.max(index + 1), partition: partition.clone() }
        } else {
            Stage::Writing { done: mount.followed(), total }
        };
        let moved_on = std::mem::discriminant(&now) != std::mem::discriminant(&stage);
        if now != stage && (moved_on || told.elapsed() >= PROGRESS_EVERY) {
            stage = now;
            ctx.send(Event::Progress(stage.clone()));
            told = Instant::now();
        }
    }
    let ended = child.wait().context("wait for update_engine")?;
    status.join().expect("the status reader does not panic").context("read update_engine's status")?;
    logged.join().expect("the log reader does not panic").context("read update_engine's log")?;
    match (ended.code(), error) {
        (_, Some(code)) => Ok(code),
        (Some(code), None) => Ok(code),
        (None, None) => bail!("update_engine was ended by {ended}"),
    }
}

/// Hand each line of `from` to `each` without its line ending, until the
/// writer closes it.
fn lines(from: impl Read, mut each: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
    let mut reader = BufReader::new(from);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        each(String::from_utf8_lossy(&line).trim_end_matches(['\n', '\r']))?;
    }
}

/// The phone this recovery is packed for, by the codename in the device
/// configuration its own ramdisk carries.
fn own_codename() -> Result<String> {
    let path = Path::new("/").join(skyward_config::ramdisk::CONFIG);
    let config = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    skyward_config::codename(&config).with_context(|| format!("read {}", path.display()))
}

/// Write the image being served to the partition the screen picks among
/// those it can go to, each of which it is told the room of; `file_name`
/// is the name of its file, where it is one on the phone. A partition the
/// phone has in each slot is written as it lies. A logical one is first
/// made as large as the image, and super is written whole, both once the
/// recovery has moved off the installed system, and neither while an
/// update is in flight, whose partitions they are. Nothing is written on
/// too little charge, as with a package, and Skyward packed for another
/// phone goes nowhere.
fn flash_image(ctx: &mut Context, image: &Image, file_name: Option<&str>) -> Result<Done> {
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    let (partitions, slot, dir) = match prepare_image(ctx, image, file_name, Path::new(fuse::PACKAGE))? {
        Ok(prepared) => prepared,
        Err(refusal) => return Ok(Done::Decided(Outcome::Refused(refusal))),
    };
    ctx.send(Event::Image { kind: image.kind, size: image.layout.size, partitions: partitions.clone() });
    let (partition, slots) = match ctx.commands.recv() {
        Ok(Command::Flash { partition, slots }) => (partition, slots),
        Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
        Ok(other) => bail!("an image waiting for its partition was told {other:?}"),
    };
    let target = partitions.iter().find(|c| c.target.name == partition).with_context(|| format!("{partition} is not among {partitions:?}"))?.target.clone();
    flash_target(ctx, Path::new(fuse::PACKAGE), image, &dir, slot, &partition, &target, &slots)?;
    Ok(Done::Decided(Outcome::Flashed { partition, slots }))
}

/// Check an image and work out where it can go. `source` holds the image,
/// either the package itself or a file unpacked from it. Nothing is written.
fn prepare_image(
    _ctx: &Context,
    image: &Image,
    file_name: Option<&str>,
    source: &Path,
) -> Result<std::result::Result<(Vec<crate::Candidate>, Slot, PathBuf), Refusal>> {
    if matches!(image.kind, ImageKind::Boot { .. }) {
        let mut package = BufReader::with_capacity(1 << 20, File::open(source).context("open the image")?);
        let own = own_codename()?;
        if let Some(named) = crate::upgrade::made_for(&mut image::Expanded::new(&mut package, &image.layout))?
            && named != own
        {
            return Ok(Err(Refusal::OtherSkyward(named)));
        }
    }
    let dir = PathBuf::from(skyward_block::BY_NAME);
    let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
    // A super that does not read lists no partition to write into.
    let rooms = skyward_vab::slot_rooms(slot).unwrap_or_else(|e| {
        let _ = kmsg(&format!("install: super lists no logical partitions: {e:#}"));
        Vec::new()
    });
    let logical: Vec<String> = rooms.iter().map(|(name, _)| name.clone()).collect();
    let all = image::targets(image.kind, file_name.map(image::named), &dir, &logical)?;
    let state = skyward_vab::snapshot_state()?;
    let offered: Vec<Target> = all.iter().filter(|t| state == SnapshotState::None || t.place == Place::Slotted).cloned().collect();
    if offered.is_empty() {
        let refusal = match image.kind {
            _ if !all.is_empty() => Refusal::Pending(state),
            ImageKind::Other => Refusal::Unknown,
            _ => Refusal::NoPartition,
        };
        return Ok(Err(refusal));
    }
    let layout = &image.layout;
    let mut file = BufReader::with_capacity(1 << 20, File::open(source).context("open the image")?);
    let needs = image::needs(&mut image::Expanded::new(&mut file, layout), image.kind, layout)?;
    let partitions = image::candidates(offered, needs, &dir, |device| skyward_block::size_bytes(device), &rooms)?;
    Ok(Ok((partitions, slot, dir)))
}

/// Write `source` to the chosen target and slots. Where it goes and how it
/// is checked is the caller's business; this is the writing only.
fn flash_target(
    ctx: &mut Context,
    source: &Path,
    image: &Image,
    dir: &Path,
    slot: Slot,
    partition: &str,
    target: &Target,
    slots: &[Slot],
) -> Result<()> {
    let layout = &image.layout;
    let mut file = BufReader::with_capacity(1 << 20, File::open(source).context("open the image")?);
    match target.place {
        Place::Slotted => {
            ensure!(!slots.is_empty(), "no slot chosen for {partition}");
            if [skyward_systems::store::BOOT, skyward_systems::store::INIT_BOOT].contains(&partition) {
                installed_boot_set()?;
            }
            let devices: Vec<_> = slots.iter().map(|&slot| image::device(dir, partition, slot)).collect();
            write_unmounted(ctx, &mut file, layout, &devices)?;
        }
        Place::Single => {
            ensure!(slots.is_empty(), "{partition} is in no slot, and was sent to {slots:?}");
            let device = dir.join(partition);
            image::check_super(&mut image::Expanded::new(&mut file, layout), skyward_block::size_bytes(&device)?)?;
            detach_once(ctx)?;
            write_image(ctx, &mut file, layout, &[device], false)?;
        }
        Place::Logical => {
            ensure!(slots == [slot], "{partition} is a logical partition of slot {slot:?}, and was sent to {slots:?}");
            skyward_vab::can_remake(slot, partition, layout.size)?;
            detach_once(ctx)?;
            ctx.send(Event::Progress(Stage::Resizing));
            let remade = skyward_vab::remake(slot, partition, layout.size)?;
            let written = write_image(ctx, &mut file, layout, std::slice::from_ref(&remade.device), false);
            let settled = skyward_vab::settle(&remade).with_context(|| format!("put the mapping of {} away", remade.name));
            written?;
            settled?;
        }
    }
    Ok(())
}

/// Flash the partitions the user picked from a full payload update package.
/// Each is rebuilt from the package into one temporary image, checked, and
/// written before the next is extracted, so the large images are never all
/// on storage at once. Only a package chosen on the screen takes this path;
/// sideload and a package the system asked for still use update_engine.
fn flash_payload<S>(ctx: &mut Context, mount: &Mount<S>, update: &Update) -> Result<Done> {
    let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
    if let Err(refusal) = package::check(update, &phone(slot)?) {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    let state = skyward_vab::snapshot_state()?;
    if state != SnapshotState::None {
        return Ok(Done::Decided(Outcome::Refused(Refusal::Pending(state))));
    }
    if ctx.shared.cancelled() {
        return Ok(Done::Decided(Outcome::Cancelled));
    }
    // Non-official payloads are often repacked with a layout or metadata that
    // `unpayload` cannot enumerate. Partition selection is only a convenience:
    // when it cannot be determined, fall back to applying the whole package
    // with update_engine, as an ordinary OTA, instead of failing here.
    let payload = match unpayload::Payload::open(fuse::PACKAGE) {
        Ok(payload) => payload,
        Err(error) => {
            let _ = kmsg(&format!("install: cannot detect payload partitions ({error:#}); falling back to a full update"));
            return update_system(ctx, mount, update);
        }
    };
    let detected = (|| -> Result<Vec<crate::BundleImage>> {
        ensure!(!payload.is_incremental(), "incremental payloads need the old images and are not supported here");
        let partitions = payload.partitions();
        let mut images = Vec::with_capacity(partitions.len());
        for (index, partition) in partitions.iter().enumerate() {
            let size = unpayload::partition::new_size(partition)
                .with_context(|| format!("partition {} has no image size", partition.partition_name))?;
            images.push(crate::BundleImage { index, entry: partition.partition_name.clone(), name: partition.partition_name.clone(), size });
        }
        ensure!(!images.is_empty(), "the payload names no partition with an image size");
        Ok(images)
    })();
    let images = match detected {
        Ok(images) => images,
        Err(error) => {
            let _ = kmsg(&format!("install: cannot detect payload partitions ({error:#}); falling back to a full update"));
            return update_system(ctx, mount, update);
        }
    };
    ctx.send(Event::Payload { images: images.clone() });
    let (entries, pick) = match ctx.commands.recv() {
        Ok(Command::FlashBundle { entries, slots }) => (entries, slots),
        Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
        Ok(other) => bail!("a payload waiting for its partitions was told {other:?}"),
    };
    ensure!(!entries.is_empty(), "no partition was chosen from the payload");
    let chosen: HashSet<&str> = entries.iter().map(String::as_str).collect();
    ensure!(chosen.len() == entries.len(), "a partition was chosen more than once");
    for entry in &entries {
        ensure!(images.iter().any(|image| &image.entry == entry), "{entry} is not a partition in this payload");
    }
    let dir = PathBuf::from("/data/local/tmp").join(format!("skyward-payload-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).with_context(|| format!("make {}", dir.display()))?;
    let result = (|| -> Result<Vec<String>> {
        let mut flashed = Vec::new();
        for (number, entry) in entries.iter().enumerate() {
            let found = images.iter().find(|image| &image.entry == entry).with_context(|| format!("{entry} is not in the payload"))?;
            ctx.send(Event::BundleImage { index: number, count: entries.len(), name: found.name.clone() });
            let events = ctx.events.clone();
            let seen = AtomicU64::new(0);
            let total = AtomicU64::new(0);
            let options = unpayload::ExtractOptions {
                output_dir: dir.clone(),
                partitions: vec![entry.clone()],
                overwrite: true,
                verify: true,
                threads: NonZeroUsize::new(2),
                memory_limit: 1 << 30,
                ..unpayload::ExtractOptions::default()
            };
            let extracted = payload.extract(&options, &|event| match event {
                unpayload::Event::Started { partitions } => {
                    if let Some((_, work)) = partitions.first() {
                        total.store(*work, Ordering::Relaxed);
                    }
                }
                unpayload::Event::Progress { bytes, .. } => {
                    let done = seen.fetch_add(bytes, Ordering::Relaxed).saturating_add(bytes);
                    let total = total.load(Ordering::Relaxed);
                    let _ = events.tell(Event::Progress(Stage::Extracting { done: done.min(total), total }));
                }
                unpayload::Event::Extracted(_) => {}
            }).with_context(|| format!("extract partition {entry} from the payload"))?;
            let extracted = extracted.into_iter().find(|image| image.partition == *entry).with_context(|| format!("the payload did not produce the image for {entry}"))?;
            let work = total.load(Ordering::Relaxed);
            ctx.send(Event::Progress(Stage::Extracting { done: work, total: work }));
            let file = extracted.path;
            let length = fs::metadata(&file).with_context(|| format!("measure {}", file.display()))?.len();
            let mut open = File::open(&file).with_context(|| format!("open {}", file.display()))?;
            let image = image::open(&mut open, length).with_context(|| format!("read {} as an image", entry))?;
            let (partitions, _slot, block_dir) = prepare_image(ctx, &image, Some(&found.name), &file)?
                .map_err(|refusal| anyhow!("{entry}: cannot be flashed on this phone ({refusal:?})"))?;
            let candidate = partitions
                .iter()
                .find(|candidate| candidate.fits && candidate.target.likely)
                .or_else(|| partitions.iter().find(|candidate| candidate.fits))
                .with_context(|| format!("{entry}: no partition on this phone has room for it"))?;
            let target = candidate.target.clone();
            ensure!(target.name == found.name, "payload partition {entry} resolved to the different partition {}", target.name);
            let slots = pick.slots(target.place, slot);
            match target.place {
                Place::Slotted => ensure!(!slots.is_empty(), "no slot chosen for {entry}"),
                Place::Single => ensure!(slots.is_empty(), "{entry} is in no slot"),
                Place::Logical => ensure!(slots == [slot], "{entry} is a logical partition of slot {slot:?}"),
            }
            flash_target(ctx, &file, &image, &block_dir, slot, &found.name, &target, &slots)
                .with_context(|| format!("write {entry}"))?;
            flashed.push(target.name.clone());
            let _ = fs::remove_file(&file);
        }
        Ok(flashed)
    })();
    let _ = fs::remove_dir_all(&dir);
    let partitions = result?;
    Ok(Done::Decided(Outcome::FlashedMany { partitions }))
}

/// Flash the chosen images of a zip of partition images, each to the
/// partition it is named for or its metadata points to. All chosen images
/// are checked and unpacked before the first byte is written.
fn flash_bundle(ctx: &mut Context, images: &[crate::BundleImage]) -> Result<Done> {
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    ctx.send(Event::Bundle { images: images.to_vec() });
    let (entries, pick) = match ctx.commands.recv() {
        Ok(Command::FlashBundle { entries, slots }) => (entries, slots),
        Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
        Ok(other) => bail!("a bundle waiting for its images was told {other:?}"),
    };
    ensure!(!entries.is_empty(), "no image was chosen from the bundle");
    let chosen: HashSet<&str> = entries.iter().map(String::as_str).collect();
    ensure!(chosen.len() == entries.len(), "an image was chosen more than once");
    for entry in &entries {
        ensure!(images.iter().any(|image| &image.entry == entry), "{entry} is not an image in this bundle");
    }
    let current = skyward_vab::current_slot()?.context("not an A/B phone")?;
    let dir = PathBuf::from("/tmp").join(format!("skyward-bundle-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).with_context(|| format!("make {}", dir.display()))?;
    let result = (|| -> Result<Vec<String>> {
        struct Planned {
            name: String,
            file: PathBuf,
            image: Image,
            target: Target,
            dir: PathBuf,
            slots: Vec<Slot>,
        }
        let mut archive = ZipArchive::new(File::open(fuse::PACKAGE).context("open the bundle")?).with_context(|| "read the bundle as a zip")?;
        let mut plans = Vec::new();
        for (number, entry) in entries.iter().enumerate() {
            let found = images.iter().find(|image| &image.entry == entry).with_context(|| format!("{entry} is not in the bundle"))?;
            let file = dir.join(format!("{number:03}.img"));
            {
                let mut zipped = archive.by_index(found.index).with_context(|| format!("read {entry} from the bundle"))?;
                ensure!(zipped.name() == found.entry.as_str(), "the bundle changed while it was open");
                let mut out = File::create(&file).with_context(|| format!("make {}", file.display()))?;
                io::copy(&mut zipped, &mut out).with_context(|| format!("unpack {entry}"))?;
                out.flush().with_context(|| format!("write {}", file.display()))?;
            }
            let length = fs::metadata(&file).with_context(|| format!("measure {}", file.display()))?.len();
            let mut open = File::open(&file).with_context(|| format!("open {}", file.display()))?;
            let image = image::open(&mut open, length).with_context(|| format!("read {} as an image", found.name))?;
            let (partitions, _, block_dir) = prepare_image(ctx, &image, Some(&found.name), &file)?
                .map_err(|refusal| anyhow!("{}: cannot be flashed on this phone ({refusal:?})", found.name))?;
            let candidate = partitions
                .iter()
                .find(|candidate| candidate.fits && candidate.target.likely)
                .or_else(|| partitions.iter().find(|candidate| candidate.fits))
                .with_context(|| format!("{}: no partition on this phone has room for it", found.name))?;
            let target = candidate.target.clone();
            // Logical partitions exist only for the current slot. A user's
            // physical-slot choice must not make a logical partition fail.
            let slots = if matches!(target.place, Place::Logical) { vec![current] } else { pick.slots(target.place, current) };
            match target.place {
                Place::Slotted => ensure!(!slots.is_empty(), "no slot chosen for {}", target.name),
                Place::Single => ensure!(slots.is_empty(), "{} is in no slot", target.name),
                Place::Logical => {}
            }
            plans.push(Planned { name: found.name.clone(), file, image, target, dir: block_dir, slots });
        }
        let mut flashed = Vec::new();
        for (number, plan) in plans.iter().enumerate() {
            ctx.send(Event::BundleImage { index: number, count: plans.len(), name: plan.name.clone() });
            flash_target(ctx, &plan.file, &plan.image, &plan.dir, current, &plan.target.name, &plan.target, &plan.slots)
                .with_context(|| format!("write {}", plan.name))?;
            flashed.push(plan.target.name.clone());
        }
        Ok(flashed)
    })();
    let _ = fs::remove_dir_all(&dir);
    let partitions = result?;
    Ok(Done::Decided(Outcome::FlashedMany { partitions }))
}

/// Copy `bytes` between `input` and `output`, advancing `done` and telling
/// the caller after every chunk so that a multi-gigabyte extent can show
/// progress while it is being decoded from the compressed super image.
fn stream_bytes<R: Read, W: Write + ?Sized>(
    input: &mut R,
    output: &mut W,
    mut bytes: u64,
    done: &mut u64,
    mut report: impl FnMut(u64),
) -> Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    while bytes > 0 {
        let want = bytes.min(buf.len() as u64) as usize;
        let got = input.read(&mut buf[..want]).context("read the decompressed super image")?;
        if got == 0 {
            bail!("the compressed super image ended before its liblp extents did");
        }
        output.write_all(&buf[..got]).context("write an extracted super extent")?;
        bytes -= got as u64;
        *done = done.checked_add(got as u64).context("decoded super size overflows")?;
        report(*done);
    }
    Ok(())
}

/// Flash the partitions picked from a ZhuiMeng image pack. Ordinary images
/// are unpacked from the zip one at a time; logical partitions are copied
/// out of the zstd-wrapped raw liblp image at their linear extents without
/// ever materialising the whole super. Root replacement images are not
/// offered. All temporary files live on /data, not on the small /tmp tmpfs.
fn flash_zhuimeng(ctx: &mut Context, report: &crate::ZhuimengReport) -> Result<Done> {
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    let state = skyward_vab::snapshot_state()?;
    if state != SnapshotState::None {
        return Ok(Done::Decided(Outcome::Refused(Refusal::Pending(state))));
    }
    if ctx.shared.cancelled() {
        return Ok(Done::Decided(Outcome::Cancelled));
    }
    ctx.send(Event::Zhuimeng(report.clone()));
    let (entries, pick) = match ctx.commands.recv() {
        Ok(Command::FlashBundle { entries, slots }) => (entries, slots),
        Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
        Ok(other) => bail!("a ZhuiMeng pack waiting for its partitions was told {other:?}"),
    };
    ensure!(!entries.is_empty(), "no partition was chosen from the ZhuiMeng pack");
    let chosen: HashSet<&str> = entries.iter().map(String::as_str).collect();
    ensure!(chosen.len() == entries.len(), "a partition was chosen more than once");
    for entry in &entries {
        ensure!(
            report.images.iter().any(|image| &image.entry == entry)
                || report.logical.iter().any(|image| &image.entry == entry)
                || report.whole_super.as_ref().is_some_and(|image| &image.entry == entry),
            "{entry} is not a partition in this ZhuiMeng pack"
        );
    }
    let current = skyward_vab::current_slot()?.context("not an A/B phone")?;
    let dir = PathBuf::from("/data/local/tmp").join(format!("skyward-zhuimeng-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).with_context(|| format!("make {}", dir.display()))?;
    let result = (|| -> Result<Vec<String>> {
        let mut archive = ZipArchive::new(File::open(fuse::PACKAGE).context("open the ZhuiMeng pack")?)
            .with_context(|| "read the ZhuiMeng pack as a zip")?;
        let selected: Vec<usize> = entries
            .iter()
            .filter_map(|entry| report.logical.iter().position(|image| &image.entry == entry))
            .collect();
        let mut logical_files: Vec<Option<PathBuf>> = (0..report.logical.len()).map(|_| None).collect();
        if !selected.is_empty() {
            struct Piece {
                raw: u64,
                length: u64,
                which: usize,
                file: u64,
            }
            let mut jobs = Vec::new();
            for &index in &selected {
                let image = &report.logical[index];
                ensure!(report.logical_extents.len() == report.logical.len(), "the ZhuiMeng super layout is missing extents");
                let path = dir.join(format!("logical-{index:02}.img"));
                let out = File::create(&path).with_context(|| format!("make {}", path.display()))?;
                out.set_len(image.size).with_context(|| format!("reserve {}", path.display()))?;
                let mut at = 0u64;
                for extent in &report.logical_extents[index] {
                    jobs.push(Piece { raw: extent.offset, length: extent.length, which: index, file: at });
                    at = at
                        .checked_add(extent.length)
                        .with_context(|| format!("extent length of {} overflows", image.name))?;
                }
                ensure!(at == image.size, "{}: extent lengths do not match its size", image.name);
                logical_files[index] = Some(path);
            }
            jobs.sort_by_key(|piece| piece.raw);
            let mut end = 0u64;
            for piece in &jobs {
                ensure!(piece.raw >= end, "the liblp extents overlap");
                end = piece.raw.checked_add(piece.length).context("liblp extent end overflows")?;
            }
            let total = end;
            let entry = archive.by_index(report.super_entry_index).context("open super.zst.img")?;
            let decoder = zstd::stream::read::Decoder::new(entry).context("read the zstd header of super.zst.img")?;
            let mut input = BufReader::with_capacity(1 << 20, decoder);
            let mut done = 0u64;
            let mut told = Instant::now();
            ctx.send(Event::Progress(Stage::Extracting { done: 0, total }));
            for piece in jobs {
                let gap = piece.raw - done;
                if gap > 0 {
                    let mut sink = io::sink();
                    stream_bytes(&mut input, &mut sink, gap, &mut done, |_| {})?;
                }
                let path = logical_files[piece.which].as_ref().with_context(|| "a logical image had no temporary file")?;
                let mut out = OpenOptions::new().write(true).open(path).with_context(|| format!("open {}", path.display()))?;
                out.seek(SeekFrom::Start(piece.file)).with_context(|| format!("seek {}", path.display()))?;
                stream_bytes(&mut input, &mut out, piece.length, &mut done, |done| {
                    if told.elapsed() >= PROGRESS_EVERY || done == total {
                        let _ = ctx.events.tell(Event::Progress(Stage::Extracting { done: done.min(total), total }));
                        told = Instant::now();
                    }
                })?;
                out.flush().with_context(|| format!("write {}", path.display()))?;
            }
        }
        let mut flashed = Vec::new();
        for (number, entry) in entries.iter().enumerate() {
            if let Some(found) = report.whole_super.as_ref().filter(|image| &image.entry == entry) {
                // The partition table could not be read, so the safe fallback is
                // the whole raw super. Decompress it completely, then write it as
                // one unslotted image; no liblp metadata is needed for this.
                ctx.send(Event::BundleImage { index: number, count: entries.len(), name: found.name.clone() });
                let file = dir.join("super-whole.img");
                {
                    ctx.send(Event::Progress(Stage::Extracting { done: 0, total: 0 }));
                    let zipped = archive.by_index(found.index).context("open super.zst.img")?;
                    ensure!(zipped.name() == found.entry.as_str(), "the ZhuiMeng pack changed while it was open");
                    let decoder = zstd::stream::read::Decoder::new(zipped).context("read the zstd stream of super.zst.img")?;
                    let mut input = BufReader::with_capacity(1 << 20, decoder);
                    let mut out = File::create(&file).context("create the whole-super temporary file")?;
                    let mut buf = vec![0u8; 1 << 20];
                    let mut done = 0u64;
                    let mut told = Instant::now();
                    loop {
                        let got = input.read(&mut buf).context("decompress super.zst.img")?;
                        if got == 0 {
                            break;
                        }
                        out.write_all(&buf[..got]).context("write the decompressed whole super")?;
                        done = done.checked_add(got as u64).context("decompressed super size overflows")?;
                        if told.elapsed() >= PROGRESS_EVERY {
                            let _ = ctx.events.tell(Event::Progress(Stage::Extracting { done, total: 0 }));
                            told = Instant::now();
                        }
                    }
                    out.flush().context("flush the whole-super temporary file")?;
                    ensure!(done > 0, "super.zst.img decompressed to an empty image");
                    let _ = ctx.events.tell(Event::Progress(Stage::Extracting { done, total: done }));
                    let _ = kmsg(&format!("install: {} could not be split; decompressed {done} bytes for a whole-super write", found.name));
                }
                let length = fs::metadata(&file).context("measure the decompressed whole super")?.len();
                let device = PathBuf::from(skyward_block::BY_NAME).join(&found.name);
                let capacity = skyward_block::size_bytes(&device).with_context(|| format!("measure {}", device.display()))?;
                ensure!(length <= capacity, "the decompressed super is {length} bytes, more than the {capacity} its partition holds");
                detach_once(ctx)?;
                let mut open = File::open(&file).context("open the decompressed whole super")?;
                write_image(ctx, &mut open, &Layout::whole(length), std::slice::from_ref(&device), false)
                    .with_context(|| format!("write the whole {}", found.name))?;
                flashed.push(found.name.clone());
                let _ = fs::remove_file(&file);
            } else if let Some(index) = report.logical.iter().position(|image| &image.entry == entry) {
                let found = &report.logical[index];
                ctx.send(Event::BundleImage { index: number, count: entries.len(), name: found.name.clone() });
                let file = logical_files[index].as_ref().with_context(|| format!("{} was not extracted", found.name))?;
                let length = fs::metadata(file).with_context(|| format!("measure {}", file.display()))?.len();
                let mut open = File::open(file).with_context(|| format!("open {}", file.display()))?;
                let image = image::open(&mut open, length).with_context(|| format!("read {} as a filesystem image", found.name))?;
                let (partitions, _slot, block_dir) = prepare_image(ctx, &image, Some(&found.name), file)?
                    .map_err(|refusal| anyhow!("{}: cannot be flashed on this phone ({refusal:?})", found.name))?;
                let candidate = partitions
                    .iter()
                    .find(|candidate| candidate.fits && candidate.target.likely)
                    .or_else(|| partitions.iter().find(|candidate| candidate.fits))
                    .with_context(|| format!("{}: no partition on this phone has room for it", found.name))?;
                let target = candidate.target.clone();
                ensure!(target.name == found.name, "logical partition {} resolved to the different partition {}", found.name, target.name);
                ensure!(matches!(target.place, Place::Logical), "{} did not resolve to a logical partition", found.name);
                let slots = vec![current];
                flash_target(ctx, file, &image, &block_dir, current, &target.name, &target, &slots)
                    .with_context(|| format!("write {}", found.name))?;
                flashed.push(target.name.clone());
                let _ = fs::remove_file(file);
            } else {
                let found = report.images.iter().find(|image| &image.entry == entry).with_context(|| format!("{entry} is not in the ZhuiMeng pack"))?;
                ctx.send(Event::BundleImage { index: number, count: entries.len(), name: found.name.clone() });
                let file = dir.join(format!("{number:03}.img"));
                {
                    let mut zipped = archive.by_index(found.index).with_context(|| format!("read {entry} from the ZhuiMeng pack"))?;
                    ensure!(zipped.name() == found.entry.as_str(), "the ZhuiMeng pack changed while it was open");
                    let mut out = File::create(&file).with_context(|| format!("make {}", file.display()))?;
                    io::copy(&mut zipped, &mut out).with_context(|| format!("unpack {entry}"))?;
                    out.flush().with_context(|| format!("write {}", file.display()))?;
                }
                let length = fs::metadata(&file).with_context(|| format!("measure {}", file.display()))?.len();
                let mut open = File::open(&file).with_context(|| format!("open {}", file.display()))?;
                let image = image::open(&mut open, length).with_context(|| format!("read {} as an image", found.name))?;
                let (partitions, _slot, block_dir) = prepare_image(ctx, &image, Some(&found.name), &file)?
                    .map_err(|refusal| anyhow!("{}: cannot be flashed on this phone ({refusal:?})", found.name))?;
                let candidate = partitions
                    .iter()
                    .find(|candidate| candidate.fits && candidate.target.likely)
                    .or_else(|| partitions.iter().find(|candidate| candidate.fits))
                    .with_context(|| format!("{}: no partition on this phone has room for it", found.name))?;
                let target = candidate.target.clone();
                let slots = if matches!(target.place, Place::Logical) { vec![current] } else { pick.slots(target.place, current) };
                match target.place {
                    Place::Slotted => ensure!(!slots.is_empty(), "no slot chosen for {}", target.name),
                    Place::Single => ensure!(slots.is_empty(), "{} is in no slot", target.name),
                    Place::Logical => {}
                }
                flash_target(ctx, &file, &image, &block_dir, current, &target.name, &target, &slots)
                    .with_context(|| format!("write {}", found.name))?;
                flashed.push(target.name.clone());
                let _ = fs::remove_file(&file);
            }
        }
        Ok(flashed)
    })();
    let _ = fs::remove_dir_all(&dir);
    let partitions = result?;
    Ok(Done::Decided(Outcome::FlashedMany { partitions }))
}

/// Write the image `file` holds to `devices` as `layout` lays it out and
/// read it back, telling the screen how far it is.
fn write_image<R: Read + io::Seek>(ctx: &Context, file: &mut R, layout: &Layout, devices: &[PathBuf], footer: bool) -> Result<()> {
    let mut told: Option<Instant> = None;
    image::write(file, layout, devices, footer, &mut |done, total| {
        if done == total || told.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            ctx.send(Event::Progress(Stage::Flashing { done, total }));
            told = Some(Instant::now());
        }
    })
}

/// Write the image to partitions the phone has in each slot. One of them
/// that is mounted, as the one the firmware the phone's programs load is
/// on, comes off its mount points while it is written, and goes back on
/// them after, holding what was written; where a program holds it there,
/// nothing is written. One marked read-only, as Android marks what it
/// mounts read-only, has the mark off while it is written, as
/// update_engine takes it off the partitions it writes, and on again
/// after.
fn write_unmounted<R: Read + io::Seek>(ctx: &Context, file: &mut R, layout: &Layout, devices: &[PathBuf]) -> Result<()> {
    let mut released = Vec::new();
    let mut unmarked = Vec::new();
    let readied = (|| -> Result<()> {
        for device in devices {
            let mounts = skyward_block::mount::release(device).with_context(|| format!("take {} off its mount points", device.display()))?;
            released.push((device, mounts));
            if skyward_block::read_only(device)? {
                skyward_block::set_read_only(device, false)?;
                unmarked.push(device);
            }
        }
        Ok(())
    })();
    let ended = readied.and_then(|()| write_image(ctx, file, layout, devices, true));
    for device in unmarked {
        if let Err(e) = skyward_block::set_read_only(device, true) {
            let _ = kmsg(&format!("install: {} is left writable: {e:#}", device.display()));
        }
    }
    for (device, mounts) in released.iter().filter(|(_, mounts)| !mounts.is_empty()) {
        match skyward_block::mount::restore(device, mounts) {
            Ok(()) => {
                let _ = kmsg(&format!("install: {} is mounted again where it was", device.display()));
            }
            Err(e) => {
                let _ = kmsg(&format!("install: {} is not mounted again where it was: {e:#}", device.display()));
            }
        }
    }
    ended
}

/// Run the install script of the zip being served, `size` bytes, once the
/// user agrees, or at once where the system asked for it, as Android's
/// recovery runs one, among what the recoveries such scripts are written
/// for give them: their shell at /sbin, and the slot's partitions mapped
/// writable and unmounted. Where the screen asked for it, the zip is first
/// checked to be signed with one of the phone's update keys.
fn run_script(ctx: &mut Context, size: u64) -> Result<Done> {
    if let Some(refusal) = short_of_charge(ctx.origin)? {
        return Ok(Done::Decided(Outcome::Refused(refusal)));
    }
    if ctx.options.signed {
        match verify_signature(ctx, size)? {
            Verdict::Signed => {}
            Verdict::Unsigned => return Ok(Done::Decided(Outcome::Refused(Refusal::Unsigned))),
            Verdict::Unverified => return Ok(Done::Decided(Outcome::Refused(Refusal::Unverified))),
            Verdict::Stopped => return Ok(Done::Decided(Outcome::Cancelled)),
        }
    }
    // The screen may have left the page before it heard the package came.
    if ctx.shared.cancelled() {
        return Ok(Done::Decided(Outcome::Cancelled));
    }
    // A script may write over any partition, so whoever is at the screen
    // agrees to it first; the system agreed to what it asked for.
    if !matches!(ctx.origin, Origin::Asked { .. }) {
        ctx.send(Event::Script);
        match ctx.commands.recv() {
            Ok(Command::Install) => {}
            Ok(Command::Cancel) | Err(_) => return Ok(Done::Decided(Outcome::Cancelled)),
            Ok(other) => bail!("a script waiting to be agreed to was told {other:?}"),
        }
    }
    let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
    extract_script()?;
    shell_at_sbin()?;
    let kept = hold(ctx, slot)?;
    installed_boot_set()?;
    detach_once(ctx)?;
    // While an update is in flight, the slot's partitions in super are its
    // and stay unmapped.
    let mapped = match skyward_vab::snapshot_state()? {
        SnapshotState::None => skyward_vab::map_slot(slot)?,
        state => {
            let _ = kmsg(&format!("install: the slot's partitions stay unmapped while an update is in flight ({state:?})"));
            SlotMaps::default()
        }
    };
    let mounted = skyward_block::mount::mount_ids()?;
    let ran = run_binary(ctx);
    if let Err(e) = clean_up(&mounted, &mapped) {
        let _ = kmsg(&format!("install: not all the script left behind was taken away: {e:#}"));
    }
    // What the script wrote over goes back however it ended, and so does
    // the recovery of the slot that starts next, which a package that
    // installs to the other slot switches to.
    if let Some(kept) = &kept {
        reflash(ctx, kept, skyward_vab::boot::next_slot().context("ask which slot starts next"));
    }
    let (code, wipe_cache) = ran?;
    Ok(Done::Script { code, wipe_cache })
}

/// Check the zip being served, `size` bytes, was signed with one of the
/// phone's update keys, telling the screen how much of it the check has
/// read; the screen leaving the page stops it.
fn verify_signature(ctx: &Context, size: u64) -> Result<Verdict> {
    let certificates = File::open(signature::CERTIFICATES).with_context(|| format!("open {}", signature::CERTIFICATES))?;
    let keys = signature::keys(BufReader::new(certificates)).with_context(|| format!("read {}", signature::CERTIFICATES))?;
    let package = File::open(fuse::PACKAGE).context("open the package")?;
    let mut told: Option<Instant> = None;
    let verdict = signature::verify(package, size, &keys, |done, total| {
        if done == total || told.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            ctx.send(Event::Progress(Stage::Signature { done, total }));
            told = Some(Instant::now());
        }
        !ctx.shared.cancelled()
    })?;
    let _ = kmsg(&format!("install: the zip's signature: {verdict:?}"));
    Ok(verdict)
}

/// Put the zip's install script where it runs from, for anyone to run.
fn extract_script() -> Result<()> {
    let zip = File::open(fuse::PACKAGE).context("open the package")?;
    let mut zip = zip::ZipArchive::new(BufReader::new(zip)).context("read the zip directory")?;
    let mut script = zip.by_name(package::UPDATE_BINARY).context("open the install script")?;
    match fs::remove_file(BINARY) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("take away the {BINARY} an earlier install left")),
    }
    let mut out = OpenOptions::new().write(true).create_new(true).open(BINARY).with_context(|| format!("make {BINARY}"))?;
    io::copy(&mut script, &mut out).with_context(|| format!("write {BINARY}"))?;
    out.set_permissions(fs::Permissions::from_mode(0o755)).with_context(|| format!("make {BINARY} runnable"))
}

/// Give scripts written for other recoveries the shell they start with.
fn shell_at_sbin() -> Result<()> {
    let link = Path::new(SBIN_SHELL);
    match fs::symlink_metadata(link) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("look at {SBIN_SHELL}")),
    }
    let dir = link.parent().expect("the link is in a folder");
    fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))?;
    symlink(SHELL, link).with_context(|| format!("link {SBIN_SHELL} to {SHELL}"))
}

/// A line one of the install script's outputs gave.
enum Said {
    Request(Request),
    /// A line on the request pipe asking for nothing this recovery knows.
    Unknown(String),
    /// A line the script, or a program it ran, wrote to its output.
    Output(String),
}

/// A process group, all that is still in it ended once this is let go.
struct Group(libc::pid_t);

impl Drop for Group {
    fn drop(&mut self) {
        // A group that has ended already is no one's to end.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

/// Run the install script: show what it prints and how far it says it is,
/// keep all it asks for and writes in the log, and give how it ended and
/// whether it asked for the cache partition to be erased after. What it
/// leaves running is ended with it.
fn run_binary(ctx: &Context) -> Result<(i32, bool)> {
    let mut log = File::create(SCRIPT_LOG).with_context(|| format!("create {SCRIPT_LOG}"))?;
    let (requests_read, requests_write) = pipe()?;
    let (output_read, output_write) = pipe()?;
    let fd = requests_write.as_raw_fd();
    let mut command = std::process::Command::new(BINARY);
    command.args([API_VERSION, &fd.to_string(), fuse::PACKAGE]);
    // A script started again after a restart cut it off is told so, as
    // Android's own recovery tells it, to pick up where it was.
    if ctx.origin == (Origin::Asked { retry: true }) {
        command.arg(RETRY);
    }
    command
        .current_dir("/")
        .env("PATH", SCRIPT_PATH)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output_write.try_clone().context("share the script's output")?))
        .stderr(Stdio::from(output_write));
    // The script keeps its end of the request pipe across exec, makes files
    // as Android's recovery has it make them, and leads a process group of
    // its own, for what it leaves running to be ended with it.
    unsafe {
        command.pre_exec(move || {
            libc::umask(0o022);
            if libc::setpgid(0, 0) == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().with_context(|| format!("start {BINARY}"))?;
    let group = Group(child.id() as libc::pid_t);
    ctx.send(Event::Running);
    // The outputs close once only the script and what it runs hold them.
    drop(command);
    drop(requests_write);

    let (tx, rx) = mpsc::channel();
    let output_tx = tx.clone();
    // Neither reader is waited for: what the script leaves running may
    // hold its outputs open past its end.
    thread::spawn(move || {
        lines(File::from(requests_read), |line| {
            let said = script::parse(line).map_or_else(|| Said::Unknown(line.to_string()), Said::Request);
            let _ = tx.send(said);
            Ok(())
        })
    });
    thread::spawn(move || {
        lines(File::from(output_read), |line| {
            let _ = output_tx.send(Said::Output(line.to_string()));
            Ok(())
        })
    });

    let started = Instant::now();
    let mut bar = Bar::default();
    let thousandths = |bar: &Bar| bar.share(started.elapsed()).map(|share| (share * 1000.0).round() as u16);
    let (mut shown, mut told) = (None, Instant::now());
    let mut wipe_cache = false;
    let mut ended = None;
    let mut others_ended = false;
    loop {
        match rx.recv_timeout(PROGRESS_EVERY) {
            // An empty line only ends the one before it, in the recoveries
            // these scripts are written for.
            Ok(Said::Request(Request::Print(text))) if text.is_empty() => {}
            Ok(Said::Request(Request::Print(text))) => {
                writeln!(log, "{text}").context("write the log")?;
                ctx.send(Event::Print(text));
            }
            Ok(Said::Request(Request::WipeCache)) => {
                writeln!(log, "[asked for the cache partition to be erased after]").context("write the log")?;
                wipe_cache = true;
            }
            Ok(Said::Request(Request::Log(text))) => writeln!(log, "{text}").context("write the log")?,
            Ok(Said::Request(Request::Other(what))) => writeln!(log, "[asked for {what}]").context("write the log")?,
            Ok(Said::Request(moving)) => bar.hear(&moving, started.elapsed()),
            Ok(Said::Unknown(line)) => writeln!(log, "[unknown request] {line}").context("write the log")?,
            Ok(Said::Output(line)) => writeln!(log, "{line}").context("write the log")?,
            Err(RecvTimeoutError::Timeout) => {}
            // Every output has closed: the script, and all it ran, are done.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if let Some(now) = thousandths(&bar).filter(|&now| shown != Some(now) && told.elapsed() >= PROGRESS_EVERY) {
            shown = Some(now);
            told = Instant::now();
            ctx.send(Event::Progress(Stage::Script { thousandths: now }));
        }
        if ended.is_none() {
            ended = child.try_wait().context("see whether the install script has ended")?.map(|status| (status, Instant::now()));
        }
        if let Some((_, at)) = ended {
            if at.elapsed() >= LINGER && !others_ended {
                unsafe { libc::kill(-group.0, libc::SIGKILL) };
                others_ended = true;
            }
            if at.elapsed() >= LINGER * 2 {
                writeln!(log, "[a program the script ran still holds its output, and is left]").context("write the log")?;
                break;
            }
        }
    }
    // Where the script got last, which telling the screen at most so often
    // may have held back.
    if let Some(last) = thousandths(&bar).filter(|&last| shown != Some(last)) {
        ctx.send(Event::Progress(Stage::Script { thousandths: last }));
    }
    let status = match ended {
        Some((status, _)) => status,
        None => child.wait().context("wait for the install script")?,
    };
    writeln!(log, "[ended: {status}]").context("write the log")?;
    Ok((status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)), wipe_cache))
}

/// Take away what the script mounted and left mounted, the latest first,
/// and undo how the slot's partitions were mapped for it; and mount
/// /metadata again as the recovery keeps it, for a script that took it
/// away.
fn clean_up(before: &[(i32, PathBuf)], mapped: &SlotMaps) -> Result<()> {
    let kept: HashSet<i32> = before.iter().map(|(id, _)| *id).collect();
    for (_, point) in skyward_block::mount::mount_ids()?.into_iter().rev().filter(|(id, _)| !kept.contains(id)) {
        skyward_block::mount::umount_detach(&point)?;
    }
    skyward_vab::unmap_slot(mapped)?;
    remount_metadata()
}

/// What the phone tells the computer it is.
fn banner(mode: &str) -> Vec<u8> {
    let p = |name| prop(name).unwrap_or_default();
    adb::banner(mode, &p("ro.product.name"), &p("ro.product.model"), &p("ro.product.device"))
}

fn failed(e: anyhow::Error) -> Outcome {
    Outcome::Failed(Failure::Error(format!("{e:#}")))
}

/// A pipe, both ends closed on exec.
fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error()).context("make a pipe");
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}
