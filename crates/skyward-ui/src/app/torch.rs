//! The torch, through MediaTek's flashlight core node on prague.
//!
//! `torchbrightness` takes mA and turns the flash LED into a torch while
//! non-zero; writing 0 turns it off again. The module set that creates the
//! node (flashlight, leds-mt6379, leds-mt6379pmic, mcupm_v3,
//! mtk_peak_power_budget) is loaded at boot from `devices/prague.toml`.

use std::fs;

/// The flashlight core's torch brightness attribute.
pub const TORCH: &str = "/sys/class/flashlight_core/flashlight/torchbrightness";

/// How bright the torch is while on, in mA. 100 mA is a plain torch level.
pub const BRIGHTNESS: u32 = 100;

/// Turn the torch on or off; returns whether the node took the write.
pub fn set(on: bool) -> bool {
    let value = if on { format!("{BRIGHTNESS}\n") } else { "0\n".to_string() };
    fs::write(TORCH, value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_node_is_the_flashlight_core_one() {
        assert_eq!(TORCH, "/sys/class/flashlight_core/flashlight/torchbrightness");
    }
}
