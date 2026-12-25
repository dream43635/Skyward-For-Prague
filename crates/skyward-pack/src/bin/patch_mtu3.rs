//! Patch /lib/modules/mtu3.ko inside a vendor_boot image's vendor ramdisk:
//! turn the `cbz x8, offload_not_ready` at ssusb_set_mode+0x8c (0x263c) into a NOP
//! so switching to host mode doesn't require the offload provider to be registered.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use skyward_bootimg::{Ramdisk, VendorBootImage};

#[path = "../avb.rs"]
mod avb;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let (inp, outp) = match (args.next(), args.next()) {
        (Some(a), Some(b)) => (a, b),
        _ => bail!("usage: patch_mtu3 <stock vendor_boot.img> <out.img>"),
    };
    let mut bytes = std::fs::read(&inp).with_context(|| format!("read {inp}"))?;
    let size = bytes.len();
    let rollback = avb::stock_rollback_index(&bytes).context("no avb footer in stock")?;
    let mut img = VendorBootImage::parse(&bytes)?;
    let fragments = img.fragments()?;
    let mut patched = false;
    for (i, frag) in fragments.iter().enumerate() {
        let Ok(mut rd) = Ramdisk::decode(frag) else { continue };
        let Some(e) = rd.find("lib/modules/mtu3.ko") else { continue };
        let mut data = e.data.clone();
        let at = 0x5070 + 0x263cusize;
        let nop = [0xd5, 0x03, 0x20, 0x1f];
        let expect = [0x48, 0x05, 0x00, 0xb4];
        if data.get(at..at + 4) != Some(&expect[..]) {
            bail!("mtu3.ko at 0x{at:x} is {:02x?}, expected cbz", data.get(at..at + 4));
        }
        data[at..at + 4].copy_from_slice(&nop);
        let old_sha = hex::encode(Sha256::digest(&e.data));
        let new_sha = hex::encode(Sha256::digest(&data));
        println!("fragment {i}: mtu3.ko len {} old sha {old_sha} new sha {new_sha}", data.len());
        rd.replace("lib/modules/mtu3.ko", data)?;
        img.set_fragment(i, rd.encode()?)?;
        patched = true;
        break;
    }
    if !patched { bail!("mtu3.ko not found in any fragment"); }
    let rebuilt = img.to_bytes()?;
    let whole = avb::footed(&rebuilt, "vendor_boot", size, &Sha256::digest(&rebuilt), rollback)?;
    std::fs::write(&outp, &whole).with_context(|| format!("write {outp}"))?;
    println!("wrote {outp} ({} bytes, sha256 {})", whole.len(), hex::encode(Sha256::digest(&whole)));
    Ok(())
}