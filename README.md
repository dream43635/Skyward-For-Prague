# Skyward for REDMI K90 Max (prague)

一个把 [Skyward](https://github.com/kirklin/skyward) v0.6.1 recovery 移植到 **REDMI K90 Max（代号 `prague`，联发科天玑 9500 / MT6993）** 的项目。

Skyward 是用 Rust 从零编写的 recovery：解密 data、安装与 OTA 更新、备份、WLAN、MTP、adb 与 fastbootd，直接运行手机原厂固件里的驱动和服务。

- 上游：[kirklin/skyward](https://github.com/kirklin/skyward)（作者 [kirklin](https://github.com/kirklin) 及贡献者）
- dali（K80 Ultra）0.6.1 移植基础：[KohomDon/skyward-dali](https://github.com/KohomDon/skyward-dali)（dali 0.3.1 移植最初由 [localhosts-A](https://github.com/localhosts-A/skyward) 完成）
- K90 Max (prague) 适配：**Micro_Luobo**（重编译）

完整的上游功能与原理说明见 [README-upstream.md](README-upstream.md) / [README-upstream.zh-CN.md](README-upstream.zh-CN.md)；dali 移植说明见 [README-dali.md](README-dali.md)。

## 状态

在真机上验证过（OS4.0.6.0.XAACNXM，OS4.0.7.0.XAACNXM也可以，Android 17，内核 `6.12.69-android16-6-g586bfab1b9c5-abogki536749445-4k`）：

| 功能 | 状态 |
| --- | --- |
| 亮屏 / 显示 | 可用 |
| 触摸（Goodix / FocalTech） | 可用 |
| data 解密（锁屏密码） | 可用 |
| MTP / adb | 可用 |
| OTG 主机模式 + U 盘（FAT32 / exFAT） | 可用（`devices/prague.d/prague-otg.sh` 开机自启，插上 OTG 自动切 host） |
| WLAN | 可用（`devices/prague.d/prague-wlan.sh` 开机自启，自动连上保存过的网络） |
| 自动更新（连上 Wi-Fi 后从本仓库 GitHub Release 下载并刷入） | 可用（v0.1 起，见「自动更新」） |
| 振动 | 可用（v0.2.4已修） |
| U 盘 NTFS | 不支持（内核未编译 NTFS） |

> 红米K90Max官方刷机包详见https://miuiver.com/tag/prague-stable-rom/
（如刷recovery失败可自行下载当前系统版本的官方卡刷包提取vendor_boot）
## 相对 dali 0.6.1 的改动

| 文件 | 改动 |
| --- | --- |
| `devices/prague.toml` | 新增。prague 设备配置（天玑 9500、1280×2772 @480dpi、`vendor_boot` 分区、stock OS4.0.6.0.XAACNXM）。 |
| `crates/skyward-block/src/fstab.rs` | `FILES` 表增加 `/vendor/etc/fstab.mt6993`、`/odm/etc/fstab.mt6993`。不认这张表，`persist` 就不挂载，KeyMint 起不来，data 解不开。 |
| `crates/skyward/src/input.rs` | 触摸面板被接受后，延迟 1/2/4/8 秒重写配置里的 `touch_writes`。prague 的 Goodix 驱动在恢复阶段还没准备好时会返回 `-EINVAL`（日志 `failed send rawdata cmd 0, ret -22`），只写一次的话坐标模式实际上没打开。 |
| `crates/skyward-pack/src/bin/patch_mtu3.rs` | 新增。修补原厂 `vendor_boot` vendor ramdisk 里 `/lib/modules/mtu3.ko` 的 offload 检查（`cbz` 改成 NOP）。prague 的 `usb_offload.ko` 在恢复环境 probe 失败，不打这个补丁 `ssusb_set_mode(host)` 不会真正启动 host。OTG 必需。 |
| `crates/skyward-ui/src/pages.rs`、`app/frame.rs`、`app/draw.rs`、`widgets.rs` | 关于本机页新增「K90 Max 适配」行，作者行显示为「原作者：Kirk Lin」。 |
| `crates/skyward-bootimg/src/ramdisk.rs` | 给 unix-only 的导入/函数加 `#[cfg(unix)]`，让 host 版 `skyward-pack` 能在 Windows 上编（Android 侧行为不变）。 |
| `crates/skyward-programs/Cargo.toml`、`src/lib.rs` | 把 `skyward-omapi` 与 `secure` / `naming` 模块限制到 Android 目标，同上为了 host 端打包器可编译。 |
| `devices/prague.toml` 的 `[modules].load` 与 `[touch].writes` | 触摸：`xiaomi_touch_prague`、`goodix_core_prague`、`focaltech_touch_prague`（会自动带出 scp 等依赖）；`/sys/class/touch/touch_dev/enable_touch_raw = 0`。 |
| `devices/prague.d/prague-wlan.sh`、`skyward-prague-wlan.rc` | 新增。照 dali 0.6.1 的 WLAN 脚本适配 MT6653（`wlan_drv_gen4m_6993_6653`），开机拉起 conninfra / WLAN / 校准和 wpa_supplicant。 |
| `devices/prague.d/prague-otg.sh`、`skyward-prague-otg.rc` | 新增。OTG watcher 开机自启（usb_role `16751000.usb0`），插上 OTG 转接头自动切 host。 |
| `crates/skyward-info/src/lib.rs` | 新增 `PORT_VERSION = "v0.1"`：本移植版在 UI 里显示的版本（关于本机、设备信息、设置），也是自动更新比较用的版本；上游 `VERSION`（0.6.1）保留给 MTP / 诊断。 |
| `devices/prague.toml` 的 `skyward_repository` | 指向本仓库 `dream43635/skyward-prague`；「Skyward 更新」页和自动更新都问它要最新 Release。 |
| `crates/skyward/src/ui.rs`、`updates.rs` | 自动更新：连上 Wi-Fi 后查本仓库最新 Release，比 `PORT_VERSION` 新且有本机包时自动下载、校验、写入 recovery 分区（每次启动试一次）。更新比较用移植版版本号。 |

### OTG / WLAN 自启

`devices/prague.d/` 里的 `prague-otg.sh`、`prague-wlan.sh` 和两个 `.rc` 由 `skyward-pack` 打包进镜像，开机由 init 自动启动：OTG watcher 在后台等 OTG 接入并切 host（日志在 `/dev/kmsg`，`skyward-otg:` 前缀）；WLAN 脚本拉起 MT6653 的 conninfra / 校准和 wpa_supplicant，Skyward 会自己连上保存过的网络。`scripts/otg_watch.sh` 是早期手动调试版，保留作参考。

## 自动更新（v0.1 起）

`devices/prague.toml` 顶部的 `skyward_repository = "dream43635/skyward-prague"` 是本仓库。每次开机后 Wi-Fi 一连上（拿到地址），Skyward 会自动：

1. 问 GitHub `releases/latest` 要最新 Release；
2. 拿 tag（`v0.1`、`v0.2`…）与镜像里的 `skyward_info::PORT_VERSION` 对比；
3. 若有更新版本，在该 Release 的附件里找文件名以 `skyward-<tag>-prague-` 开头、`.zip` 结尾的包；
4. 下载（SHA-256 用 GitHub 给出的 digest 校验，失败会重试/等网络），确认 zip 里只有一个 `.img`、镜像是 Skyward 且 codename 是 `prague`；
5. 写入当前启动槽和另一个装着 Skyward 的槽的 `vendor_boot` 分区并回读校验（电量太低会拒绝写入，不会写坏）；
6. 成功后设置页的「Skyward 更新」会显示已更新，进去点「重启到 Recovery」即可用上新版本。

每次启动只自动尝试一次；失败不会反复刷。手动检查/更新按钮仍在「设置 → Skyward 更新」。

### 发布一个新版本（Release 约定）

1. 把 `crates/skyward-info/src/lib.rs` 里的 `PORT_VERSION` 改成新版本，例如 `"v0.2"`，重新构建镜像；
2. 用 `scripts/make-release.sh <img 路径> <版本号>` 生成 `skyward-<版本号>-prague-<stock>.zip`（zip 里只放一个同名 `.img`）；
3. 在本仓库 GitHub 建 Release：**Tag 必须写成 `v0.2` 这种带 `v` 的 semver**（不要用 `recovery` 之类的名字），把 zip 作为附件上传，发布（不要勾 prerelease）；
4. 手机上开着 Skyward recovery 并连上 Wi-Fi，下次开机（或在更新页手动检查）就会自动更新。

> 注意：`/releases/latest` 取的是最近发布的正式 Release（不算 draft / prerelease）。如果旧 Release 的 tag 不是 `v` 开头的 semver（比如 `recovery`），只要新建了一个更新的 `vX.Y` Release 就不会再被取到。

## 构建

需要：Rust（`rust-toolchain.toml` 指定的版本，实测 1.100.0）、`aarch64-linux-android` target、Android NDK r29、cargo-ndk（实测 4.x）、以及 PATH 里有一个 `lz4`（`skyward-pack` 打包时调用）。

```sh
# Rust 部分
export ANDROID_NDK_HOME=/path/to/android-ndk-r29

cargo ndk -t arm64-v8a --platform 30 build --release -p skyward
RUSTFLAGS="-C target-feature=+crt-static" \
  cargo ndk -t arm64-v8a --platform 30 build --release -p skyward-system-init --target-dir target/system-init
cargo build --release -p skyward-pack
cargo build --release -p skyward-pack --bin patch_mtu3
```

基底与打包（`<stock>` 是你手机系统包里的原厂 `vendor_boot.img`，例如从 OS4.0.6.0.XAACNXM 全量包的 payload 里提取）：

```sh
# 1) 给原厂 vendor_boot 里的 mtu3.ko 打 OTG 补丁
target/release/patch_mtu3 <stock-vendor_boot.img> vendor_boot-mtu3patched.img

# 2) 用打好补丁的基底构建 Skyward recovery 镜像
target/release/skyward-pack recovery \
  --stock vendor_boot-mtu3patched.img \
  --binary target/aarch64-linux-android/release/skyward \
  --system-init target/system-init/aarch64-linux-android/release/system-init \
  --config devices/prague.toml \
  --font resources/fonts/MiSansVF.ttf \
  --mono resources/fonts/KirkMono-Regular.ttf \
  --mono-license resources/fonts/KirkMono-OFL.txt \
  --out skyward-v0.6.1-prague-OS4.0.6.0.img
```

`patch_mtu3` 针对的是 OS4.0.6.0.XAACNXM 原厂 `mtu3.ko` 的具体指令（会校验字节，不匹配会报错退出）。系统更新后内核模块变了就需要重新确认。

## 刷入 / 回退

> 本机的 recovery 在 **`vendor_boot`** 分区（不是 `recovery`），且没有独立 recovery 分区。**先备份**你当前的原厂 vendor_boot。

```sh
# 回退
fastboot flash vendor_boot stock-vendor_boot-OS4.0.6.0.img
fastboot reboot

# 刷入 Skyward
fastboot flash vendor_boot skyward-v0.6.1-prague-OS4.0.6.0.img
fastboot reboot recovery
```

刷入需要已解锁 bootloader。测试用镜像（OS4.0.6.0 基底）的 SHA256：`F08275C54AC4C03162C1C8A050763DBF14E9F848107122854638E72648BC4F69`（`skyward-v0.6.1-prague-OS4.0.6.0-v6-credit.img`）。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/` | Skyward 全部源码（recovery 本体、UI、打包器、解密、MTP、网络等），结构与上游一致 |
| `devices/prague.toml` | K90 Max 设备配置（含 `skyward_repository`） |
| `devices/prague.d/` | 开机自启脚本与 init rc：`prague-otg.sh`、`prague-wlan.sh` 及对应 `.rc` |
| `devices/dali.toml`、`devices/dali.d/`、`devices/dali-wlan.sh` | dali 移植保留的原文件 |
| `crates/skyward-pack/src/bin/patch_mtu3.rs` | 原厂 vendor_boot 的 mtu3.ko OTG 补丁工具 |
| `scripts/otg_watch.sh` | OTG host 模式 watcher（实验/手动） |
| `resources/fonts/` | UI 与终端字体 |
| `README-upstream.md` / `README-upstream.zh-CN.md` | 上游原版说明 |
| `README-dali.md` | dali 移植说明 |
| `assets/`、`slides/` | 上游截图与介绍图 |

## 许可与致谢

- Skyward 本体以 **AGPL-3.0-or-later** 发布，作者 [kirklin](https://github.com/kirklin) 及贡献者；本项目同样沿用 AGPL-3.0，见 [LICENSE](LICENSE)。
- dali（K80 Ultra）的 Skyward 0.6.1 移植：[KohomDon/skyward-dali](https://github.com/KohomDon/skyward-dali)；更早的 0.3.1 移植与真机验证来自 [localhosts-A/skyward](https://github.com/localhosts-A/skyward)。
- K90 Max (prague) 适配、重编译：Micro_Luobo。
- 本仓库不包含任何小米/联发科闭源固件；`vendor_boot` 基底请自行从设备或官方 OTA 获取。

## 实机演示

<img width="1280" height="2772" alt="b9f47fedf126d051e44d78dda8b76326" src="https://github.com/user-attachments/assets/326465e3-cd1d-4ed5-819d-038dddb63e04" />
<img width="1280" height="2772" alt="9fab3a577fbfe141dcac5f4092d63fff" src="https://github.com/user-attachments/assets/9227fc5c-cc8f-4a9e-9039-ade9a381b023" />
<img width="1280" height="2772" alt="0a1c7a6c9e404d2e5406d6b0c51e3b9a" src="https://github.com/user-attachments/assets/0c25d60a-d595-4744-a565-2e90581cb351" />


