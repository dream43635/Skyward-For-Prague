//! Read an installed APK's own application label without starting Android.
//!
//! Recovery has no package manager, so the name shown on the launcher is not
//! available from `packages.list`.  The label lives in the binary manifest as
//! a string resource; read the manifest and resolve that resource in the APK's
//! resource table, preferring its Simplified Chinese translation.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn u16_at(b: &[u8], p: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(p..p + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(p..p + 4)?.try_into().ok()?))
}

struct Pool {
    strings: Vec<String>,
}

impl Pool {
    fn parse(b: &[u8], p: usize) -> Option<Self> {
        if u16_at(b, p)? != 1 {
            return None;
        }
        let header = u16_at(b, p + 2)? as usize;
        let size = u32_at(b, p + 4)? as usize;
        let end = p.checked_add(size)?.min(b.len());
        let count = u32_at(b, p + 8)? as usize;
        let flags = u32_at(b, p + 16)?;
        let strings_start = u32_at(b, p + 20)? as usize;
        let base = p.checked_add(strings_start)?;
        if base > end || count > end.saturating_sub(p + header) / 4 {
            return None;
        }
        let utf8 = flags & 0x100 != 0;
        let mut strings = Vec::with_capacity(count);
        for i in 0..count {
            let off = u32_at(b, p + header + i * 4)? as usize;
            let start = base.checked_add(off)?;
            let text = if utf8 {
                let mut q = start;
                // UTF-8 pools store the UTF-16 length first, then byte length.
                let first = *b.get(q)?;
                q += 1;
                if first & 0x80 != 0 {
                    q += 1;
                }
                let first = *b.get(q)? as usize;
                q += 1;
                let n = if first & 0x80 != 0 {
                    let second = *b.get(q)? as usize;
                    q += 1;
                    ((first & 0x7f) << 8) | second
                } else {
                    first
                };
                let bytes = b.get(q..q.checked_add(n)?)?;
                String::from_utf8_lossy(bytes).into_owned()
            } else {
                let mut q = start;
                let first = u16_at(b, q)? as u32;
                q += 2;
                let n = if first & 0x8000 != 0 {
                    let second = u16_at(b, q)? as u32;
                    q += 2;
                    ((first & 0x7fff) << 16) | second
                } else {
                    first
                } as usize;
                let bytes = b.get(q..q.checked_add(n.checked_mul(2)?)?)?;
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|x| u16::from_le_bytes([x[0], x[1]]))
                    .collect();
                String::from_utf16_lossy(&units)
            };
            strings.push(text);
        }
        Some(Self { strings })
    }

    fn get(&self, i: u32) -> Option<&str> {
        self.strings.get(i as usize).map(String::as_str)
    }
}

enum Label {
    Text(String),
    Reference(u32),
}

fn manifest_label(b: &[u8]) -> Option<Label> {
    if u16_at(b, 0)? != 3 {
        return None;
    }
    let mut p = u16_at(b, 2)? as usize;
    let mut pool: Option<Pool> = None;
    while p.checked_add(8)? <= b.len() {
        let kind = u16_at(b, p)?;
        let size = u32_at(b, p + 4)? as usize;
        if size < 8 {
            break;
        }
        if kind == 1 {
            pool = Pool::parse(b, p);
        } else if kind == 0x102 {
            let strings = pool.as_ref()?;
            if strings.get(u32_at(b, p + 20)?)? != "application" {
                p = p.checked_add(size)?;
                continue;
            }
            let attr_start = p.checked_add(16)?.checked_add(u16_at(b, p + 24)? as usize)?;
            let attr_size = u16_at(b, p + 26)? as usize;
            let attr_count = u16_at(b, p + 28)? as usize;
            for i in 0..attr_count {
                let a = attr_start.checked_add(i.checked_mul(attr_size)?)?;
                let name = strings.get(u32_at(b, a + 4)?)?;
                if name != "label" {
                    continue;
                }
                let raw = u32_at(b, a + 8)?;
                let dtype = *b.get(a + 15)?;
                let data = u32_at(b, a + 16)?;
                if raw != u32::MAX {
                    let text = strings.get(raw)?;
                    if !text.is_empty() {
                        return Some(Label::Text(text.to_string()));
                    }
                }
                return match dtype {
                    0x03 => strings.get(data).map(|s| Label::Text(s.to_string())),
                    0x01 | 0x07 => Some(Label::Reference(data)),
                    _ => None,
                };
            }
            return None;
        }
        p = p.checked_add(size)?;
    }
    None
}

/// The package name declared by the APK's root `<manifest package="...">`.
/// This reads only the binary manifest, which is cheap enough to index the
/// stock applications on the mounted system partitions.
fn manifest_package(b: &[u8]) -> Option<String> {
    if u16_at(b, 0)? != 3 {
        return None;
    }
    let mut p = u16_at(b, 2)? as usize;
    let mut pool: Option<Pool> = None;
    while p.checked_add(8)? <= b.len() {
        let kind = u16_at(b, p)?;
        let size = u32_at(b, p + 4)? as usize;
        if size < 8 {
            break;
        }
        if kind == 1 {
            pool = Pool::parse(b, p);
        } else if kind == 0x102 {
            let strings = pool.as_ref()?;
            if strings.get(u32_at(b, p + 20)?)? != "manifest" {
                return None;
            }
            let attr_start = p.checked_add(16)?.checked_add(u16_at(b, p + 24)? as usize)?;
            let attr_size = u16_at(b, p + 26)? as usize;
            let attr_count = u16_at(b, p + 28)? as usize;
            for i in 0..attr_count {
                let a = attr_start.checked_add(i.checked_mul(attr_size)?)?;
                if strings.get(u32_at(b, a + 4)?)? != "package" {
                    continue;
                }
                let raw = u32_at(b, a + 8)?;
                let text = if raw != u32::MAX {
                    strings.get(raw)?
                } else if *b.get(a + 15)? == 0x03 {
                    strings.get(u32_at(b, a + 16)?)?
                } else {
                    return None;
                };
                return (!text.is_empty()).then(|| text.to_string());
            }
            return None;
        }
        p = p.checked_add(size)?;
    }
    None
}

struct Package {
    id: u32,
    start: usize,
    end: usize,
}

struct Table {
    strings: Pool,
    packages: Vec<Package>,
}

impl Table {
    fn parse(b: &[u8]) -> Option<Self> {
        if u16_at(b, 0)? != 2 {
            return None;
        }
        let mut p = u16_at(b, 2)? as usize;
        let mut strings = None;
        let mut packages = Vec::new();
        while p.checked_add(8)? <= b.len() {
            let kind = u16_at(b, p)?;
            let size = u32_at(b, p + 4)? as usize;
            if size < 8 {
                break;
            }
            if kind == 1 {
                strings = Pool::parse(b, p);
            } else if kind == 0x200 {
                packages.push(Package {
                    id: u32_at(b, p + 8)?,
                    start: p,
                    end: p.checked_add(size)?.min(b.len()),
                });
            }
            p = p.checked_add(size)?;
        }
        Some(Self { strings: strings?, packages })
    }

    fn resolve(&self, b: &[u8], target: u32, depth: u8) -> Option<String> {
        if depth > 6 {
            return None;
        }
        let package_id = (target >> 24) & 0xff;
        let type_id = (target >> 16) & 0xff;
        let entry_index = (target & 0xffff) as usize;
        let mut best: Option<(i32, u32, u32)> = None; // score, value type, data
        for package in self.packages.iter().filter(|x| x.id == package_id) {
            let header = u16_at(b, package.start + 2)? as usize;
            let mut p = package.start.checked_add(header)?;
            while p.checked_add(8)? <= package.end {
                let kind = u16_at(b, p)?;
                let size = u32_at(b, p + 4)? as usize;
                if size < 8 || p.checked_add(size)? > package.end {
                    break;
                }
                if kind == 0x201 && *b.get(p + 8)? == type_id as u8 {
                    let chunk_header = u16_at(b, p + 2)? as usize;
                    let count = u32_at(b, p + 12)? as usize;
                    let entries_start = u32_at(b, p + 16)? as usize;
                    // ResTable_config starts after the type header; language and
                    // country occupy bytes 8 and 10 of the config structure.
                    let config = p.checked_add(20)?;
                    let lang = b.get(config + 8..config + 10)?;
                    let country = b.get(config + 10..config + 12)?;
                    let score = match lang {
                        b"zh" => match country {
                            b"CN" => 50,
                            b"SG" => 48,
                            b"\0\0" => 45,
                            b"TW" | b"HK" | b"MO" => 40,
                            _ => 35,
                        },
                        b"\0\0" => 5,
                        b"en" => 2,
                        // This configuration is not one we prefer; skip it
                        // without skipping ahead in the chunk list.
                        _ => {
                            p = p.checked_add(size)?;
                            continue;
                        }
                    };
                    if entry_index >= count || best.is_some_and(|x| x.0 >= score) {
                        p = p.checked_add(size)?;
                        continue;
                    }
                    let table = p.checked_add(chunk_header + entry_index * 4)?;
                    let off = u32_at(b, table)?;
                    if off == u32::MAX {
                        p = p.checked_add(size)?;
                        continue;
                    }
                    let entry = p.checked_add(entries_start)?.checked_add(off as usize)?;
                    let flags = u16_at(b, entry + 2)?;
                    if flags & 0x0001 != 0 || flags & 0x0008 != 0 {
                        // Complex (bag/style) and compact entries are not plain
                        // strings. App labels in the tested APKs use the normal
                        // ResTable_entry + Res_value form.
                        p = p.checked_add(size)?;
                        continue;
                    }
                    let entry_size = u16_at(b, entry)? as usize;
                    let value = entry.checked_add(entry_size)?;
                    let dtype = *b.get(value + 3)? as u32;
                    let data = u32_at(b, value + 4)?;
                    best = Some((score, dtype, data));
                }
                p = p.checked_add(size)?;
            }
        }
        let (_, dtype, data) = best?;
        let text = match dtype {
            0x03 => self.strings.get(data)?.to_string(),
            0x01 | 0x07 => return self.resolve(b, data, depth + 1),
            _ => return None,
        };
        Some(text).filter(|s| !s.trim().is_empty())
    }
}

fn read_label(apk: &Path) -> Option<String> {
    let file = File::open(apk).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut manifest = Vec::new();
    zip.by_name("AndroidManifest.xml").ok()?.read_to_end(&mut manifest).ok()?;
    let label = match manifest_label(&manifest)? {
        Label::Text(text) => text,
        Label::Reference(id) => {
            let mut resources = Vec::new();
            zip.by_name("resources.arsc").ok()?.read_to_end(&mut resources).ok()?;
            let table = Table::parse(&resources)?;
            table.resolve(&resources, id, 0)?
        }
    };
    let label = label.trim().to_string();
    (!label.is_empty()).then_some(label)
}

static LABELS: OnceLock<Mutex<HashMap<PathBuf, Option<String>>>> = OnceLock::new();
static PACKAGES: OnceLock<Mutex<HashMap<PathBuf, Option<String>>>> = OnceLock::new();

/// A label already worked out by the background reader, if there is one.
/// The page thread never opens an APK itself.
pub fn cached_app_label(apk: &Path) -> Option<String> {
    LABELS.get()?.lock().ok()?.get(apk)?.clone()
}

/// Label declared by the APK (preferring zh-CN / zh-SG resources). A missing
/// or unreadable APK simply has no label; the caller keeps the package name.
pub fn app_label(apk: &Path) -> Option<String> {
    let cache = LABELS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(cache) = cache.lock() {
        if let Some(label) = cache.get(apk) {
            return label.clone();
        }
    }
    let label = read_label(apk);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(apk.to_path_buf(), label.clone());
    }
    label
}

/// Package name declared by the APK. Cached by path because the stock app
/// index is built once and later reads use the same files.
pub fn app_package(apk: &Path) -> Option<String> {
    let cache = PACKAGES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(cache) = cache.lock() {
        if let Some(package) = cache.get(apk) {
            return package.clone();
        }
    }
    let package = (|| {
        let file = File::open(apk).ok()?;
        let mut zip = zip::ZipArchive::new(file).ok()?;
        let mut manifest = Vec::new();
        zip.by_name("AndroidManifest.xml").ok()?.read_to_end(&mut manifest).ok()?;
        manifest_package(&manifest)
    })();
    if let Ok(mut cache) = cache.lock() {
        cache.insert(apk.to_path_buf(), package.clone());
    }
    package
}
