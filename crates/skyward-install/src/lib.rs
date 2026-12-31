//! Installing a package that a computer sends with `adb sideload`, or that
//! is a file on the phone: A/B update packages, which the phone's own
//! update_engine applies, zips that install themselves by running the
//! script inside them, and partition images, which are written here.

pub mod adb;
pub mod asked;
pub mod blockmap;
pub mod commands;
pub mod fuse;
pub mod image;
pub mod keep;
pub mod ota;
pub mod package;
pub mod script;
pub mod signature;
pub mod upgrade;
pub mod wipe;
pub mod zhuimeng;

#[cfg(target_os = "android")]
mod ffs;
#[cfg(target_os = "android")]
mod run;

pub use image::{Candidate, Filesystem, ImageKind, Place, Ramdisk, Target};
#[cfg(target_os = "android")]
pub use run::{Detach, Installer};
use skyward_info::{Battery, Charge};
use skyward_vab::{Slot, SnapshotState};

/// The least charge to install on, without and with a charger, as
/// Android's recovery asks.
const BATTERY_ALONE: u8 = 20;
const BATTERY_CHARGING: u8 = 15;

/// The least charge to install on, with a charger in or not.
pub fn least_charge(charging: bool) -> u8 {
    if charging {
        BATTERY_CHARGING
    } else {
        BATTERY_ALONE
    }
}

/// Too little charge to write the phone's partitions on: the level, and
/// whether a charger is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LowCharge {
    pub level: u8,
    pub charging: bool,
}

/// The charge `battery` holds, where it is too little to install on, to
/// write an image or Skyward's own build, or to restore a backup. A charger
/// is in while the battery charges, is full, or is held from charging.
pub fn low_charge(battery: &Battery) -> Option<LowCharge> {
    let charging = matches!(battery.charge, Charge::Charging | Charge::Full | Charge::NotCharging);
    (battery.level < least_charge(charging)).then_some(LowCharge { level: battery.level, charging })
}

/// The charge the battery holds now, where it is too little; while no
/// driver tells of a battery, nothing is held back for it.
pub fn low_charge_now() -> anyhow::Result<Option<LowCharge>> {
    Ok(skyward_info::battery_now()?.as_ref().and_then(low_charge))
}

/// Why `battery` holds too little charge to install on, if it does.
pub fn battery_refusal(battery: &Battery) -> Option<Refusal> {
    low_charge(battery).map(|LowCharge { level, charging }| Refusal::Battery { level, charging })
}

/// Where the installer keeps what update_engine wrote while it last
/// installed an update, in the recovery service's own folder.
pub const ENGINE_LOG: &str = "/skyward/run/update_engine.log";

/// Where the installer keeps what the install script it last ran showed
/// and asked for, with what it and the programs it ran wrote, in the
/// recovery service's own folder.
pub const SCRIPT_LOG: &str = "/skyward/run/install-script.log";

/// One image inside a zip of partition images, as the zip names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleImage {
    /// Its index in the zip archive.
    pub index: usize,
    /// Its path inside the zip.
    pub entry: String,
    /// The file name it will be flashed under, which decides the partition
    /// for images that say nothing of where they go themselves.
    pub name: String,
    /// Its size in the zip's directory, uncompressed.
    pub size: u64,
}

/// A zip of partition images: fastboot-style `boot.img`, `vendor_boot.img`
/// and the like, with no update payload and no install script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub images: Vec<BundleImage>,
}

/// What a ZhuiMeng image pack holds. Its real partitions are split between
/// ordinary image files and the logical partitions inside a zstd-wrapped
/// raw liblp super image; the images under `alternatives` replace a boot
/// partition only when that pack's root option is used.
///
/// Reading this report never writes a partition; the chosen images can be
/// flashed afterwards through [`Command::FlashBundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZhuimengReport {
    /// Ordinary fastboot-style images, excluding root replacements and the
    /// compressed super image.
    pub images: Vec<BundleImage>,
    /// Logical partitions found in the active liblp metadata slot, named
    /// without their slot suffix (for example `mi_ext`).
    pub logical: Vec<BundleImage>,
    /// The linear extents of each logical partition in `logical`, in the
    /// same order. Offsets are from the start of the raw super image.
    pub logical_extents: Vec<Vec<zhuimeng::Extent>>,
    /// Root implementations that replace boot or init_boot.
    pub alternatives: Vec<BundleImage>,
    pub super_entry_index: usize,
    /// Size of `super.zst.img` as stored in the zip's directory.
    pub super_archive_size: u64,
    /// Sum of the active logical partitions' linear extents.
    pub logical_bytes: u64,
    /// liblp metadata major.minor version.
    pub metadata_version: String,
    /// Set when the liblp metadata could not be read. The pack then falls
    /// back to flashing the whole decompressed super instead of individual
    /// logical partitions; `logical` and `logical_extents` are empty.
    pub whole_super: Option<BundleImage>,
    /// Why automatic partition detection fell back to the whole super, for
    /// diagnostics. `None` means the liblp metadata was read normally.
    pub fallback: Option<String>,
}

/// Which slots a picked bundle image goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleSlots {
    Current,
    Other,
    Both,
}

impl BundleSlots {
    pub const ALL: [BundleSlots; 3] = [BundleSlots::Current, BundleSlots::Other, BundleSlots::Both];

    pub fn slots(self, place: Place, current: Slot) -> Vec<Slot> {
        match (place, self) {
            (Place::Single, _) => Vec::new(),
            (Place::Logical, _) | (Place::Slotted, BundleSlots::Current) => vec![current],
            (Place::Slotted, BundleSlots::Other) => vec![current.other()],
            (Place::Slotted, BundleSlots::Both) => vec![Slot::A, Slot::B],
        }
    }
}

/// What the screen asks of an install besides the package.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// This recovery goes back into the recovery partitions an install
    /// writes over.
    pub keep: bool,
    /// A zip with an install script runs only if it was signed with one of
    /// the keys the phone's updates are signed with.
    pub signed: bool,
}

/// What the installer tells the screen, in the order it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// USB is ready for `adb sideload`.
    Waiting,
    /// A package of this many bytes is being looked at: one the computer
    /// started sending, or a file on the phone.
    Checking { size: u64 },
    /// An update package passed the checks and waits for
    /// [`Command::Install`] before anything is written: the version it
    /// brings, and whether all user data is to be erased before that
    /// system starts. One that erases always waits, and so does one from a
    /// file on the phone, which a single tap picks.
    Ready { version: Option<String>, wipe: bool },
    /// An update package passed the checks and is being installed; the
    /// version it brings.
    Installing { version: Option<String> },
    /// Super has no room to keep the running system beside the new one, so
    /// the update writes over it: until it finishes, the phone may not
    /// start.
    Overwriting,
    /// A partition image, held until [`Command::Flash`] says where it goes:
    /// the bytes it takes in a partition, and the partitions of this phone
    /// it can go to, those the image points to first, each with the room it
    /// has for the image.
    Image { kind: ImageKind, size: u64, partitions: Vec<Candidate> },
    /// A zip of partition images, held until [`Command::FlashBundle`]
    /// names the ones to write and the slots.
    Bundle { images: Vec<BundleImage> },
    /// A full payload update package, whose partitions the user may pick:
    /// each is named as its manifest names it, in manifest order, with the
    /// size of the image it will be extracted to. Held until
    /// [`Command::FlashBundle`] names the ones to write and the slots.
    Payload { images: Vec<BundleImage> },
    /// The next image of a bundle is being prepared and written: its
    /// sequence number, the number of images picked, and its file name.
    BundleImage { index: usize, count: usize, name: String },
    /// A ZhuiMeng image pack was read without writing anything. The page
    /// only shows what was recognised; leaving it cancels the inspection.
    Zhuimeng(ZhuimengReport),
    /// A zip that installs itself by running the script inside it, held
    /// until [`Command::Install`]: a script may write over any partition,
    /// so it always waits.
    Script,
    /// A system to install beside the installed one, held until
    /// [`Command::InstallSystem`] says how much room its root takes: its
    /// name, its version, and the sizes there is room for, the least first.
    System { name: String, version: String, sizes: Vec<u64> },
    /// The install script has started.
    Running,
    /// A line the install script shows.
    Print(String),
    Progress(Stage),
    /// The install wrote over this recovery in the recovery partitions,
    /// which the screen asked to keep: how writing it back went.
    Reflashed(Reflash),
    /// In rescue, the computer asked for all user data to be erased: the
    /// screen erases it and says how that went with [`Command::Wiped`].
    Wipe,
    /// In rescue, the computer asked for the phone to leave for `target`:
    /// empty for the system, or `bootloader`, `fastboot`, `recovery` or
    /// `rescue`. The installer finishes after it.
    Reboot(String),
    /// In rescue, what the computer asked for last ended this way; the
    /// computer may ask for more.
    Done(Outcome),
    Finished(Outcome),
}

/// How this recovery went back into the recovery partitions an install
/// wrote over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reflash {
    /// Into those of these slots.
    Written(Vec<Slot>),
    /// It could not be, for this reason.
    Failed(String),
}

/// How far the work is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// update_engine writes the new system: the bytes of its payload read
    /// so far.
    Writing { done: u64, total: u64 },
    /// It reads back what it wrote, one partition after another.
    Verifying { index: usize, count: usize, partition: String },
    /// It runs the package's own last steps and switches slots.
    Finishing,
    /// The logical partition an image goes to is made as large as the
    /// image, in super's own record of its partitions.
    Resizing,
    /// An image is written and read back: bytes so far, of all.
    Flashing { done: u64, total: u64 },
    /// A partition image is being rebuilt from the payload's operations:
    /// bytes of operation data handled so far, of all for this partition.
    Extracting { done: u64, total: u64 },
    /// The install script runs, as far as it says it is, in thousandths.
    Script { thousandths: u16 },
    /// The zip's signature is checked: bytes read so far of what it is a
    /// signature of, and of all of that.
    Signature { done: u64, total: u64 },
    /// This recovery is written back into the recovery partitions the
    /// install wrote over, and read back: bytes so far, of all.
    Reflashing { done: u64, total: u64 },
    /// Room for a system is set aside in the data partition: bytes so far,
    /// of all.
    Allocating { done: u64, total: u64 },
    /// The system's root is written and read back: bytes so far, of all.
    Root { done: u64, total: u64 },
    /// The system's boot set is put in the store.
    Storing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The update is in `slot`, which starts next; `wipe` when all user data
    /// is to be erased before it does.
    Installed { slot: Slot, wipe: bool },
    /// The image is in the partition of these slots; of none, where the
    /// phone has the partition once.
    Flashed { partition: String, slots: Vec<Slot> },
    /// Every picked image of a bundle went in; their partitions, in the
    /// order they were written.
    FlashedMany { partitions: Vec<String> },
    /// The install script ran to its end; `wipe_cache` when it asked for
    /// the cache partition to be erased after.
    Ran { wipe_cache: bool },
    /// The system of this name is installed beside the installed one.
    SystemInstalled { name: String },
    /// Stopped before anything was written.
    Cancelled,
    /// Not installed, for this reason; nothing was written.
    Refused(Refusal),
    Failed(Failure),
}

/// Why a package is not installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A file this recovery cannot install.
    Unknown,
    /// A partition image, where the system asked for a package that
    /// installs itself.
    Image,
    /// An update package that is not for A/B phones; the type it names.
    NotAb(String),
    /// A package in misc that does not say it erases the phone for good;
    /// the type it names.
    NotBrick(String),
    /// A package that erases the phone for good and names no phone, where
    /// the system is signed with the keys its maker keeps.
    NoSerial,
    /// The phone came to the recovery after its kernel stopped: an install
    /// the system asked for before that is not started, as Android's own
    /// recovery does not start one.
    Panicked,
    /// Made for other devices: the ones it names.
    OtherDevice(String),
    /// An image of Skyward packed for another phone, the one it names: it
    /// carries that phone's configuration, and would not run this one.
    OtherSkyward(String),
    /// Made for particular phones, not this one.
    OtherSerial,
    /// An incremental package, which needs snapshots that recovery cannot
    /// make on a Virtual A/B phone.
    Incremental,
    /// Older than the installed system: both build times.
    Older { package: i64, installed: i64 },
    /// Its security patch is older than the installed one, which leaves
    /// the data partition unreadable unless it is erased.
    OlderPatch { package: String, installed: String },
    /// An image that fits no partition this phone has.
    NoPartition,
    /// Too little charge to install safely: the level, and whether a
    /// charger is in.
    Battery { level: u8, charging: bool },
    /// An earlier update is still in flight; writing over it would break
    /// it.
    Pending(SnapshotState),
    /// The computer's adb is too old to send a package a block at a time.
    OldHost,
    /// A zip with an install script that has no signature of the whole of
    /// it, where the screen asked for one.
    Unsigned,
    /// A zip with an install script whose signature was made with none of
    /// the phone's update keys, or not of the zip as it is, where the
    /// screen asked for one made with them.
    Unverified,
    /// A system to install beside the installed one, which only someone
    /// at the screen installs, not the system.
    SystemAsked,
    /// A system to install while the data partition, where its root goes,
    /// is not open.
    DataClosed,
    /// A system to install while the one of this name is installed beside
    /// the installed system already.
    SystemInstalled(String),
    /// A system whose root takes `least` bytes, where the data partition
    /// has room for `room`.
    NoRoom { least: u64, room: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// update_engine stopped with this error code.
    Engine(i32),
    /// The install script ended with this status, or 128 and the signal
    /// that ended it, as a shell tells it.
    Script(i32),
    /// The computer stopped sending: the cable came out or `adb sideload`
    /// was stopped.
    Disconnected,
    /// Reading the file on the phone failed, for this reason: the USB
    /// drive came out, or the storage failed.
    Unreadable(String),
    /// The package changed where it is while it was being read: on the
    /// computer as it was sent, or the file on the phone.
    Changed,
    /// Anything else: the error and its causes.
    Error(String),
}

/// What the screen tells the installer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Write the image held in [`Event::Image`] to `partition`, one of
    /// those it offered: in these slots where the phone has it in each, in
    /// the slot it runs from where it is a logical one, and in no slot
    /// where it has it once.
    Flash { partition: String, slots: Vec<Slot> },
    /// Write the picked images of the zip held in [`Event::Bundle`] to
    /// their own partitions, in the zip's order, to these slots where the
    /// partition has two.
    FlashBundle { entries: Vec<String>, slots: BundleSlots },
    /// Install the update held in [`Event::Ready`], or run the script held
    /// in [`Event::Script`].
    Install,
    /// Install the system held in [`Event::System`] with a root of `size`
    /// bytes, one of those it offered.
    InstallSystem { size: u64 },
    /// The user data the computer asked to be erased in [`Event::Wipe`]
    /// was erased, or was not.
    Wiped(bool),
    /// Stop without installing anything.
    Cancel,
}
