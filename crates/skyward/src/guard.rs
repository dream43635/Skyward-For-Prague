//! Hiding entries on the read-only stock partitions without trying to write
//! to erofs. A small KernelSU module keeps root-owned placeholders and binds
//! them over the chosen path on later boots; the same bind is applied at
//! once so the file manager sees the entry gone in this recovery session.

use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

const MODULE: &str = "skyward_fileguard";
const DIR: &str = "/data/adb/modules/skyward_fileguard";
const RECORDS: &str = "guarded.tsv";

const SCRIPT: &str = r##"#!/system/bin/sh
MODDIR=${0%/*}
LOG=/data/local/tmp/skyward_fileguard.log
: > "$LOG"
while IFS='	' read -r target slot kind; do
    [ -n "$target" ] || continue
    case "$target" in /*) ;; *) echo "bad target: $slot" >> "$LOG"; continue ;; esac
    case "$slot" in ''|.|..|*/*) echo "bad slot: $target" >> "$LOG"; continue ;; esac
    # Recovery sees the stock partitions below /mnt; Android mounts the same
    # directories at their normal paths. These are the mounts fixed before
    # PackageManager or other system services look at the files.
    case "$target" in
        /mnt/system/system/*) target="/system/${target#/mnt/system/system/}" ;;
        /mnt/mi_ext/system/*) target="/system/${target#/mnt/mi_ext/system/}" ;;
        /mnt/mi_product/product/pangu/system/*) target="/system/${target#/mnt/mi_product/product/pangu/system/}" ;;
        /product/pangu/system/*) target="/system/${target#/product/pangu/system/}" ;;
        /mnt/mi_ext/product/*) target="/product/${target#/mnt/mi_ext/product/}" ;;
        /mnt/mi_product/product/*) target="/product/${target#/mnt/mi_product/product/}" ;;
        /mnt/system_ext/*) target="/system_ext/${target#/mnt/system_ext/}" ;;
        /mnt/mi_ext/system_ext/*) target="/system_ext/${target#/mnt/mi_ext/system_ext/}" ;;
        /mnt/vendor_dlkm/*) target="/vendor_dlkm/${target#/mnt/vendor_dlkm/}" ;;
        /mnt/system_dlkm/*) target="/system_dlkm/${target#/mnt/system_dlkm/}" ;;
        /mnt/odm_dlkm/*) target="/odm_dlkm/${target#/mnt/odm_dlkm/}" ;;
        /mnt/vendor/*) target="/vendor/${target#/mnt/vendor/}" ;;
        /mnt/odm/*) target="/odm/${target#/mnt/odm/}" ;;
    esac
    src="$MODDIR/place/$slot"
    if [ "$kind" = "d" ]; then
        if [ ! -d "$target" ]; then echo "missing dir $target" >> "$LOG"; continue; fi
        if [ ! -d "$src" ]; then echo "missing placeholder $src" >> "$LOG"; continue; fi
        chown 0:0 "$src" 2>/dev/null || true
        chmod 0755 "$src" 2>/dev/null || true
    else
        if [ ! -f "$target" ]; then echo "missing file $target" >> "$LOG"; continue; fi
        if [ ! -f "$src" ]; then echo "missing placeholder $src" >> "$LOG"; continue; fi
        chown 0:0 "$src" 2>/dev/null || true
    fi
    chcon --reference "$target" "$src" 2>/dev/null || chcon u:object_r:system_file:s0 "$src" 2>/dev/null || true
    if mount --bind "$src" "$target"; then
        echo "hidden $target ($kind)" >> "$LOG"
    else
        echo "failed $target" >> "$LOG"
    fi
done < "$MODDIR/guarded.tsv"
"##;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    target: String,
    slot: String,
    kind: char,
}

fn read_records() -> Vec<Record> {
    let Ok(text) = fs::read_to_string(Path::new(DIR).join(RECORDS)) else { return Vec::new() };
    let mut records = Vec::new();
    for line in text.lines() {
        let mut fields = line.split('\t');
        let (Some(target), Some(slot), Some(kind), None) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let kind = kind.chars().next().unwrap_or(' ');
        if target.starts_with('/')
            && !target.chars().any(|c| c.is_control() || c == '\\' || c == '\'' || c == '"' || c == '`' || c == '$')
            && !slot.is_empty()
            && slot.chars().all(|c| c.is_ascii_digit())
            && matches!(kind, 'f' | 'd')
        {
            records.push(Record { target: target.to_string(), slot: slot.to_string(), kind });
        }
    }
    records
}

/// Whether `path` is on a mount that the kernel reports as read-only.
pub fn readonly(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return false };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return false;
    }
    (s.f_flag as u64) & (libc::ST_RDONLY as u64) != 0
}

fn chown_root(path: &Path) -> Result<()> {
    let c = CString::new(path.as_os_str().as_bytes()).context("placeholder path has a NUL")?;
    if unsafe { libc::chown(c.as_ptr(), 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("chown {}", path.display()));
    }
    Ok(())
}

/// Hide a read-only stock entry by a KernelSU module and make it disappear
/// in this recovery session too. Deleting an APK inside a stock app or
/// priv-app folder hides that whole app folder, so PackageManager never sees
/// a broken half-removed package on the next boot.
pub fn hide(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("look at {}", path.display()))?;
    if meta.file_type().is_symlink() || !(meta.is_dir() || meta.is_file()) {
        bail!("{} is a link or special file on a read-only system image", path.display());
    }
    let mut actual = path.to_path_buf();
    let mut hide_folder = meta.is_dir();
    if !hide_folder && path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("apk")) {
        if let Some(parent) = path.parent() {
            let container = parent.parent().and_then(Path::file_name).and_then(|n| n.to_str());
            if matches!(container, Some("app" | "priv-app" | "overlay")) {
                actual = parent.to_path_buf();
                hide_folder = true;
            }
        }
    }
    let recorded = actual.to_str().context("system path is not UTF-8")?;
    if recorded.contains('\t') || recorded.contains('\n') || recorded.contains('\r') {
        bail!("{} has characters that cannot be recorded", actual.display());
    }
    let root = Path::new(DIR);
    let mut records = read_records();
    let existing = records.iter().find(|r| r.target == recorded).cloned();
    let slot = match &existing {
        Some(old) => old.slot.clone(),
        None => records
            .iter()
            .filter_map(|r| r.slot.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("too many guarded files")?
            .to_string(),
    };
    let placeholder = root.join("place").join(&slot);
    if existing.is_some() {
        // An earlier recovery session wrote the module. Android's boot
        // script applies it there, but recovery must bind it again itself.
        if hide_folder && !placeholder.is_dir() || !hide_folder && !placeholder.is_file() {
            bail!("the placeholder {} of an earlier removal is missing", placeholder.display());
        }
    } else {
        fs::create_dir_all(root.join("place")).map_err(|e| anyhow::anyhow!("create {}: {e}", root.display()))?;
        for marker in ["disable", "remove"] {
            let _ = fs::remove_file(root.join(marker));
        }
        if hide_folder {
            fs::create_dir_all(&placeholder).with_context(|| format!("create {}", placeholder.display()))?;
            fs::set_permissions(&placeholder, fs::Permissions::from_mode(0o755))?;
        } else {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(meta.permissions().mode() & 0o777)
                .open(&placeholder)
                .with_context(|| format!("create {}", placeholder.display()))?;
            file.flush()?;
        }
        chown_root(&placeholder)?;
        records.push(Record { target: recorded.to_string(), slot: slot.clone(), kind: if hide_folder { 'd' } else { 'f' } });
        records.sort_by(|a, b| a.target.cmp(&b.target));
        let mut text = String::new();
        for r in &records {
            text.push_str(&format!("{}\t{}\t{}\n", r.target, r.slot, r.kind));
        }
        fs::write(root.join(RECORDS), text).with_context(|| format!("write {RECORDS}"))?;
        fs::write(
            root.join("module.prop"),
            "id=skyward_fileguard\nname=Skyward 系统文件清理\nversion=1\nversionCode=1\nauthor=Skyward\ndescription=隐藏通过 Skyward 文件管理删除的只读系统文件或应用目录。停用或删除本模块并重启即可恢复。\n",
        )
        .context("write module.prop")?;
        let script = root.join("post-fs-data.sh");
        fs::write(&script, SCRIPT).context("write post-fs-data.sh")?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).context("chmod post-fs-data.sh")?;
    }

    // Same-named placeholder in the module tree, bound now so the recovery
    // UI and other readers immediately see the entry as gone.
    let source = CString::new(placeholder.as_os_str().as_bytes())?;
    let target = CString::new(actual.as_os_str().as_bytes())?;
    let rc = unsafe { libc::mount(source.as_ptr(), target.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        // Leave the record in place only if it was actually written; return
        // an error so the file task does not claim success.
        return Err(e).with_context(|| format!("bind placeholder over {}", actual.display()));
    }
    let _ = skyward_sys::kmsg(&format!("files: hiding {} via root module {MODULE}", actual.display()));
    Ok(())
}
