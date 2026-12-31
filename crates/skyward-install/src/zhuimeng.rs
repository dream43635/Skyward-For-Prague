//! Reading the layout of the ZhuiMeng K90 Max image pack without writing
//! anything. Its `super.zst.img` is a zstd-wrapped raw liblp super image,
//! so the ordinary zip-of-images path cannot describe what is inside it.
//!
//! This only inspects the zip directory and the first few hundred KiB of
//! the decompressed liblp metadata. No partition is opened for writing.

use crate::{BundleImage, ZhuimengReport};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use skyward_sys::kmsg;
use zip::ZipArchive;

const SUPER_NAME: &str = "super.zst.img";
const GEOMETRY_OFFSET: usize = 4096;
const METADATA_START: usize = 0x3000;
const LP_GEOMETRY_MAGIC: u32 = 0x616c_4467;
const LP_METADATA_MAGIC: u32 = 0x414c_5030;
const SECTOR: u64 = 512;
const MAX_METADATA: usize = 16 << 20;

/// Root implementations bundled beside the real partitions. They replace
/// boot or init_boot when the pack's Windows flasher is told to install
/// root, so they are not ordinary partition images.
const ROOT_IMAGES: [(&str, &str); 6] = [
    ("APatch.img", "boot"),
    ("KernelSU.img", "init_boot"),
    ("KernelSU_Next.img", "init_boot"),
    ("magisk_alpha.img", "init_boot"),
    ("ReSukiSU.img", "init_boot"),
    ("SukiSU.img", "init_boot"),
];

fn child<'a>(data: &'a [u8], at: usize, len: usize, what: &str) -> Result<&'a [u8]> {
    data.get(at..at.checked_add(len).with_context(|| format!("{what} offset overflows"))?)
        .with_context(|| format!("{what} is truncated"))
}

fn u16_at(data: &[u8], at: usize, what: &str) -> Result<u16> {
    Ok(u16::from_le_bytes(child(data, at, 2, what)?.try_into().unwrap()))
}

fn u32_at(data: &[u8], at: usize, what: &str) -> Result<u32> {
    Ok(u32::from_le_bytes(child(data, at, 4, what)?.try_into().unwrap()))
}

fn u64_at(data: &[u8], at: usize, what: &str) -> Result<u64> {
    Ok(u64::from_le_bytes(child(data, at, 8, what)?.try_into().unwrap()))
}

fn c_name(bytes: &[u8], what: &str) -> Result<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = std::str::from_utf8(&bytes[..end]).with_context(|| format!("{what} is not UTF-8"))?;
    if s.is_empty() {
        bail!("{what} has an empty name");
    }
    Ok(s.to_string())
}

fn checksum(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// A linear extent inside the decompressed super image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extent {
    /// Byte offset from the start of the raw liblp super image.
    pub offset: u64,
    /// Byte length of this extent.
    pub length: u64,
}

/// The parts of liblp's geometry and a metadata slot that identify the
/// layout. Tables are checked against both SHA-256 checksums before use.
#[derive(Debug)]
struct Layout {
    version: String,
    logical: Vec<BundleImage>,
    extents: Vec<Vec<Extent>>,
    logical_bytes: u64,
}

fn parse_liblp(prefix: &[u8]) -> Result<Layout> {
    let geometry = child(prefix, GEOMETRY_OFFSET, 52, "liblp geometry")?;
    if u32_at(geometry, 0, "liblp geometry magic")? != LP_GEOMETRY_MAGIC {
        bail!("super.zst.img is not a raw liblp image");
    }
    let geometry_size = u32_at(geometry, 4, "liblp geometry size")? as usize;
    if geometry_size < 52 {
        bail!("liblp geometry is only {geometry_size} bytes");
    }
    let geometry = child(prefix, GEOMETRY_OFFSET, geometry_size, "liblp geometry")?;
    let mut checked_geometry = geometry.to_vec();
    let stored = checked_geometry[8..40].to_vec();
    checked_geometry[8..40].fill(0);
    if checksum(&checked_geometry)[..] != stored[..] {
        bail!("liblp geometry checksum does not match");
    }
    let metadata_max = u32_at(geometry, 40, "liblp metadata size")? as usize;
    let slot_count = u32_at(geometry, 44, "liblp slot count")? as usize;
    let block_size = u32_at(geometry, 48, "liblp block size")?;
    if metadata_max == 0 || metadata_max > MAX_METADATA || !metadata_max.is_power_of_two() {
        bail!("liblp metadata size {metadata_max} is out of range");
    }
    if slot_count == 0 || slot_count > 32 {
        bail!("liblp metadata slot count {slot_count} is out of range");
    }
    if block_size < 512 || block_size > 65536 || !block_size.is_power_of_two() {
        bail!("liblp logical block size {block_size} is out of range");
    }
    let end = METADATA_START
        .checked_add(metadata_max.checked_mul(slot_count).context("liblp metadata size overflows")?)
        .context("liblp metadata offset overflows")?;
    if prefix.len() < end {
        bail!("liblp metadata is truncated ({} of {end} bytes)", prefix.len());
    }

    let mut found = None;
    for slot in 0..slot_count {
        let base = METADATA_START + slot * metadata_max;
        let slot_bytes = child(prefix, base, metadata_max, "liblp metadata slot")?;
        if u32_at(slot_bytes, 0, "liblp metadata magic")? != LP_METADATA_MAGIC {
            continue;
        }
        let major = u16_at(slot_bytes, 4, "liblp major version")?;
        let minor = u16_at(slot_bytes, 6, "liblp minor version")?;
        if major != 10 {
            bail!("unsupported liblp metadata version {major}.{minor}");
        }
        let header_size = u32_at(slot_bytes, 8, "liblp header size")? as usize;
        if header_size < 128 || header_size > metadata_max {
            bail!("liblp metadata header size {header_size} is invalid");
        }
        let header = child(slot_bytes, 0, header_size, "liblp metadata header")?;
        let mut checked_header = header.to_vec();
        let stored = checked_header[12..44].to_vec();
        checked_header[12..44].fill(0);
        if checksum(&checked_header)[..] != stored[..] {
            continue;
        }
        let tables_size = u32_at(slot_bytes, 44, "liblp tables size")? as usize;
        if tables_size > metadata_max - header_size {
            bail!("liblp tables ({tables_size} bytes) do not fit in metadata slot");
        }
        let tables = child(slot_bytes, header_size, tables_size, "liblp tables")?;
        if checksum(tables)[..] != slot_bytes[48..80] {
            continue;
        }
        found = Some((major, minor, checked_header, tables.to_vec()));
        break;
    }
    let Some((major, minor, header, tables)) = found else {
        bail!("liblp metadata has no copy with matching checksums");
    };

    let table = |at: usize, entry_size: usize, what: &str| -> Result<&[u8]> {
        // The table descriptors live in the metadata header; `tables` only
        // holds the raw entry bytes they point at (offsets are relative to
        // the first entry, not to the start of the metadata header).
        let offset = u32_at(&header, at, what)? as usize;
        let count = u32_at(&header, at + 4, what)? as usize;
        let size = u32_at(&header, at + 8, what)? as usize;
        if size != entry_size {
            bail!("{what} entries are {size} bytes, expected {entry_size}");
        }
        let bytes = count.checked_mul(size).with_context(|| format!("{what} table overflows"))?;
        child(&tables, offset, bytes, what)
    };
    let partitions = table(80, 52, "liblp partition table")?;
    let extents = table(92, 24, "liblp extent table")?;
    let _groups = table(104, 48, "liblp group table")?;
    let _devices = table(116, 64, "liblp block device table")?;
    let extent_count = extents.len() / 24;
    let mut logical = Vec::new();
    let mut logical_extents = Vec::new();
    let mut logical_bytes = 0u64;
    for index in 0..partitions.len() / 52 {
        let entry = &partitions[index * 52..(index + 1) * 52];
        let raw_name = c_name(&entry[..36], "liblp partition name")?;
        let attributes = u32_at(entry, 36, "liblp partition attributes")?;
        let first = u32_at(entry, 40, "liblp first extent")? as usize;
        let count = u32_at(entry, 44, "liblp extent count")? as usize;
        let _group = u32_at(entry, 48, "liblp group index")?;
        // Inactive slot records have no extents. Also skip a slot that is
        // explicitly marked inactive, if a future image carries both.
        if count == 0 || attributes & 0x1 != 0 {
            continue;
        }
        let last = first.checked_add(count).context("liblp extent range overflows")?;
        if last > extent_count {
            bail!("liblp partition {raw_name} points past the extent table");
        }
        let mut sectors = 0u64;
        let mut parts = Vec::new();
        for k in first..last {
            let extent = &extents[k * 24..(k + 1) * 24];
            let n = u64_at(extent, 0, "liblp extent sectors")?;
            let target_type = u32_at(extent, 8, "liblp extent type")?;
            let target_data = u64_at(extent, 12, "liblp extent sector")?;
            let target_source = u32_at(extent, 20, "liblp extent source")?;
            if target_type != 0 || target_source != 0 {
                bail!("liblp partition {raw_name} is not a linear extent on the super device");
            }
            target_data.checked_mul(SECTOR).with_context(|| format!("liblp extent of {raw_name} overflows"))?;
            let length = n.checked_mul(SECTOR).with_context(|| format!("byte length of {raw_name} overflows"))?;
            parts.push(Extent { offset: target_data * SECTOR, length });
            sectors = sectors.checked_add(n).with_context(|| format!("liblp size of {raw_name} overflows"))?;
        }
        let size = sectors.checked_mul(SECTOR).with_context(|| format!("byte size of {raw_name} overflows"))?;
        let name = raw_name.strip_suffix("_a").unwrap_or(&raw_name).to_string();
        logical_bytes = logical_bytes.checked_add(size).context("total logical partition size overflows")?;
        logical.push(BundleImage { index, entry: raw_name, name, size });
        logical_extents.push(parts);
    }
    if logical.is_empty() {
        bail!("liblp metadata names no active logical partitions");
    }
    Ok(Layout { version: format!("{major}.{minor}"), logical, extents: logical_extents, logical_bytes })
}

/// Read a ZhuiMeng pack's directory and liblp metadata. `Ok(None)` means
/// this is an ordinary zip, not this kind of pack.
pub fn inspect<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<Option<ZhuimengReport>> {
    let mut super_entry = None;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).context("read the zip directory")?;
        let path = entry.name().replace('\\', "/");
        if !entry.is_dir() && path.rsplit('/').next() == Some(SUPER_NAME) {
            super_entry = Some((index, entry.size(), path));
            break;
        }
    }
    let Some((super_index, super_archive_size, super_path)) = super_entry else { return Ok(None) };

    let read_layout = (|| -> Result<Layout> {
        let entry = zip.by_index(super_index).context("open super.zst.img")?;
        let decoder = zstd::stream::read::Decoder::new(entry).context("read the zstd header of super.zst.img")?;
        let mut prefix = Vec::new();
        // Read only enough for both the geometry and every metadata copy. The
        // decoder stops here; the multi-gigabyte payload is never materialized.
        decoder.take((METADATA_START + MAX_METADATA) as u64).read_to_end(&mut prefix).context("decompress the liblp metadata")?;
        parse_liblp(&prefix)
    })();
    let (layout, fallback) = match read_layout {
        Ok(layout) => (Some(layout), None),
        Err(error) => {
            let reason = format!("{error:#}");
            let _ = kmsg(&format!("install: cannot read ZhuiMeng logical partitions ({reason}); falling back to the whole super"));
            (None, Some(reason))
        }
    };

    let mut images = Vec::new();
    let mut alternatives = Vec::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index).context("read the zip directory")?;
        let path = entry.name().replace('\\', "/");
        let above = path.starts_with('/') || path.starts_with("../") || path.contains("/../");
        let metadata = path.starts_with("META-INF/") || path.starts_with("__MACOSX/") || above;
        let Some(name) = path.rsplit('/').next() else { continue };
        if entry.is_dir() || metadata || name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".img") || name == SUPER_NAME {
            continue;
        }
        let image = BundleImage { index, entry: entry.name().to_string(), name: name.to_string(), size: entry.size() };
        if ROOT_IMAGES.iter().any(|(root, _)| root.eq_ignore_ascii_case(name)) {
            alternatives.push(image);
        } else {
            images.push(image);
        }
    }
    match layout {
        Some(layout) => {
            if images.is_empty() {
                bail!("the super image has a layout, but the pack carries no ordinary partition images");
            }
            Ok(Some(ZhuimengReport {
                images,
                logical: layout.logical,
                logical_extents: layout.extents,
                alternatives,
                super_entry_index: super_index,
                super_archive_size,
                logical_bytes: layout.logical_bytes,
                metadata_version: layout.version,
                whole_super: None,
                fallback: None,
            }))
        }
        None => Ok(Some(ZhuimengReport {
            images,
            logical: Vec::new(),
            logical_extents: Vec::new(),
            alternatives,
            super_entry_index: super_index,
            super_archive_size,
            logical_bytes: 0,
            metadata_version: String::new(),
            whole_super: Some(BundleImage {
                index: super_index,
                entry: super_path,
                name: "super".to_string(),
                size: super_archive_size,
            }),
            fallback,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bundle, Package};
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    const MAX_META: usize = 4096;
    const SLOTS: usize = 2;
    const RAW_LEN: usize = METADATA_START + MAX_META * SLOTS;

    fn put16(v: &mut [u8], at: usize, x: u16) {
        v[at..at + 2].copy_from_slice(&x.to_le_bytes());
    }
    fn put32(v: &mut [u8], at: usize, x: u32) {
        v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    }
    fn put64(v: &mut [u8], at: usize, x: u64) {
        v[at..at + 8].copy_from_slice(&x.to_le_bytes());
    }

    fn raw_super() -> Vec<u8> {
        let mut raw = vec![0u8; RAW_LEN];
        let mut geometry = vec![0u8; 52];
        put32(&mut geometry, 0, LP_GEOMETRY_MAGIC);
        put32(&mut geometry, 4, 52);
        put32(&mut geometry, 40, MAX_META as u32);
        put32(&mut geometry, 44, SLOTS as u32);
        put32(&mut geometry, 48, 4096);
        let sum = checksum(&geometry);
        geometry[8..40].copy_from_slice(&sum);
        raw[GEOMETRY_OFFSET..GEOMETRY_OFFSET + 52].copy_from_slice(&geometry);

        // One active linear partition: mi_ext_a, at sectors 2048, 208120 long.
        let mut partitions = vec![0u8; 52];
        partitions[..8].copy_from_slice(b"mi_ext_a");
        put32(&mut partitions, 40, 0);
        put32(&mut partitions, 44, 1);
        let mut extents = vec![0u8; 24];
        put64(&mut extents, 0, 208_120);
        put64(&mut extents, 12, 2048);
        let groups = vec![0u8; 48];
        let devices = vec![0u8; 64];

        let mut tables = Vec::new();
        let p_off = tables.len();
        tables.extend_from_slice(&partitions);
        let e_off = tables.len();
        tables.extend_from_slice(&extents);
        let g_off = tables.len();
        tables.extend_from_slice(&groups);
        let d_off = tables.len();
        tables.extend_from_slice(&devices);

        let mut header = vec![0u8; 128];
        put32(&mut header, 0, LP_METADATA_MAGIC);
        put16(&mut header, 4, 10);
        put16(&mut header, 6, 2);
        put32(&mut header, 8, 128);
        put32(&mut header, 44, tables.len() as u32);
        let table_sum = checksum(&tables);
        header[48..80].copy_from_slice(&table_sum);
        for (i, (off, count, size)) in
            [(p_off, 1usize, 52usize), (e_off, 1, 24), (g_off, 1, 48), (d_off, 1, 64)].into_iter().enumerate()
        {
            put32(&mut header, 80 + i * 12, off as u32);
            put32(&mut header, 84 + i * 12, count as u32);
            put32(&mut header, 88 + i * 12, size as u32);
        }
        let header_sum = checksum(&header);
        header[12..44].copy_from_slice(&header_sum);
        let (mut a, mut b) = (header, tables);
        raw[METADATA_START..METADATA_START + a.len()].copy_from_slice(&a);
        raw[METADATA_START + a.len()..METADATA_START + a.len() + b.len()].copy_from_slice(&b);
        a.clear();
        b.clear();
        raw
    }

    fn pack(raw: &[u8], super_bytes: &[u8]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in [
            ("zhuimeng/boot.img", raw_super().as_slice()),
            ("zhuimeng/APatch.img", b"root"),
            ("zhuimeng/super.zst.img", super_bytes),
        ] {
            w.start_file(name, SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            w.write_all(bytes).unwrap();
        }
        // Keep the zstd stream from looking like a partition image in the
        // ordinary bundle test.
        let _ = raw;
        w.finish().unwrap().into_inner()
    }

    #[test]
    fn reads_liblp_layout_and_sorts_root_images() {
        let raw = raw_super();
        let squeezed = zstd::stream::encode_all(raw.as_slice(), 0).unwrap();
        let bytes = pack(&raw, &squeezed);
        let Package::Zhuimeng(report) = crate::package::identify(Cursor::new(bytes)).unwrap() else {
            panic!("ZhuiMeng pack was not recognised");
        };
        assert_eq!(report.metadata_version, "10.2");
        assert_eq!(report.super_archive_size, squeezed.len() as u64);
        assert_eq!(report.logical.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["mi_ext"]);
        assert_eq!(report.logical[0].size, 208_120 * 512);
        assert_eq!(report.logical_bytes, 208_120 * 512);
        assert_eq!(report.images.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["boot.img"]);
        assert_eq!(report.alternatives.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["APatch.img"]);
        assert!(report.whole_super.is_none());
        assert!(report.fallback.is_none());
    }

    #[test]
    fn ordinary_image_bundles_stay_plain_bundles() {
        let bytes = pack(&raw_super(), b"");
        // Remove the super entry by building an ordinary bundle.
        let _ = bytes;
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        w.start_file("boot.img", SimpleFileOptions::default()).unwrap();
        w.write_all(b"image").unwrap();
        let bytes = w.finish().unwrap().into_inner();
        assert!(matches!(crate::package::identify(Cursor::new(bytes)).unwrap(), Package::Bundle(Bundle { images }) if images.len() == 1));
    }

    #[test]
    fn unreadable_partitions_fall_back_to_the_whole_super() {
        let bytes = pack(&raw_super(), b"not zstd");
        let Package::Zhuimeng(report) = crate::package::identify(Cursor::new(bytes)).unwrap() else {
            panic!("an unreadable ZhuiMeng super must stay a ZhuiMeng pack");
        };
        assert!(report.logical.is_empty());
        assert!(report.logical_extents.is_empty());
        assert_eq!(report.logical_bytes, 0);
        assert_eq!(report.metadata_version, "");
        assert_eq!(report.images.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["boot.img"]);
        assert_eq!(report.alternatives.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["APatch.img"]);
        let whole = report.whole_super.expect("the whole compressed super is offered");
        assert_eq!(whole.name, "super");
        assert_eq!(whole.entry, "zhuimeng/super.zst.img");
        assert_eq!(whole.size, "not zstd".len() as u64);
        assert!(report.fallback.is_some());

        // A readable zstd frame with damaged liblp metadata takes the same
        // fallback instead of rejecting the whole pack.
        let mut raw = raw_super();
        raw[METADATA_START + 200] ^= 0xff;
        let squeezed = zstd::stream::encode_all(raw.as_slice(), 0).unwrap();
        let Package::Zhuimeng(report) = crate::package::identify(Cursor::new(pack(&raw_super(), &squeezed))).unwrap() else {
            panic!("damaged liblp metadata must fall back to the whole super");
        };
        assert!(report.logical.is_empty());
        assert!(report.whole_super.is_some());
        assert!(report.fallback.is_some());

        let mut raw = raw_super();
        raw[METADATA_START + 200] ^= 0xff;
        let squeezed = zstd::stream::encode_all(raw.as_slice(), 0).unwrap();
        assert!(parse_liblp(&zstd_decode_prefix(&squeezed)).is_err());
    }

    fn zstd_decode_prefix(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut dec: std::io::Take<zstd::stream::read::Decoder<&[u8]>> =
            zstd::stream::read::Decoder::new(bytes).unwrap().take((METADATA_START + MAX_METADATA * SLOTS) as u64);
        dec.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn real_pack_when_requested() {
        let Ok(path) = std::env::var("SKYWARD_ZHUI_TEST_ZIP") else { return };
        let file = std::fs::File::open(path).unwrap();
        let mut zip = ZipArchive::new(file).unwrap();
        let report = inspect(&mut zip).unwrap().expect("a ZhuiMeng pack");
        eprintln!(
            "zhuimeng: {} physical, {} root alternatives, {} logical, {} bytes logical, metadata {}",
            report.images.len(),
            report.alternatives.len(),
            report.logical.len(),
            report.logical_bytes,
            report.metadata_version
        );
        assert_eq!(report.images.len(), 28);
        assert_eq!(report.alternatives.len(), 6);
        assert_eq!(report.logical.len(), 10);
        assert_eq!(report.logical_bytes, 9_853_988_864);
        assert_eq!(report.logical.iter().find(|p| p.name == "mi_ext").unwrap().size, 106_557_440);
    }
}
