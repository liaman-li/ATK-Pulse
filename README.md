# ATK-Pulse

**Windows 10 / 11 x64 鼠标电量与电压监测工具** · [下载便携版](https://github.com/liaman-li/ATK-Pulse/releases) · [V0.9.1 更新说明](docs/releases/v0.9.1.md) · [使用说明](使用说明.txt)

[![CI](https://github.com/liaman-li/ATK-Pulse/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/liaman-li/ATK-Pulse/actions/workflows/ci.yml?query=branch%3Amain)

ATK-Pulse 在任务栏显示鼠标剩余电量，在本机记录电压和电量趋势。程序使用 Rust 和 Windows 原生界面，支持将同一只鼠标的有线与无线连接合并为一个档案。程序离线运行，无需安装 Python 或登录账号。

![总览页，显示电量、连接状态和电量曲线](docs/screenshots/overview.png)

| 历史趋势 | 偏好设置 |
| --- | --- |
| ![历史趋势页](docs/screenshots/history.png) | ![偏好设置页](docs/screenshots/settings.png) |

以上界面使用演示数据。任务栏直显的效果见[任务栏示例](docs/screenshots/taskbar.png)。

## 开始使用

1. 在 [Releases](https://github.com/liaman-li/ATK-Pulse/releases) 下载 Windows x64 ZIP 和同版本的 `SHA256SUMS.txt`。解压到独立目录，运行 `ATK-Pulse\ATK-Pulse.exe`。
2. 打开偏好设置，确认鼠标型号。共用接收器可能需要手动选择型号。可在此设置低电提醒、查询间隔和登录自启。
3. 单击任务栏电量贴片或托盘图标显示或隐藏窗口。关闭主窗口后仍会采样，右键菜单可以退出。右键电量环可以选择本地图片。
4. 同一只鼠标有线、无线各成功读取一次后，在「偏好设置 → 设备档案与维护 → 关联有线与无线」确认两个档案。关联后优先读取可用的有线接口，断开后切回对应接收器。更换配对对象前请先解除关联。

### 从 V0.9.0 原目录覆盖更新

1. 下载新版 ZIP 并核对 SHA-256，先解压到临时目录。
2. 右键任务栏贴片或托盘图标，选择「退出」。只关闭窗口仍会在后台运行。
3. 打开解压出的 ATK-Pulse 文件夹，把里面的 ATK-Pulse.exe、LICENSE 和使用说明.txt 复制到旧 EXE 所在目录，替换同名文件。避免多套一层文件夹。
4. 从原路径启动，检查版本、设备档案和历史记录。设置、绑定、关联、贴片位置和登录自启均保留。自定义图片请留在原位置。

如果文件被占用或复制中断，确认程序已退出后再复制全部三个文件。不要删除原目录或覆盖应用数据。

**从 Python V0.8.8 升级**　先在旧版关闭登录自启，从托盘退出，保留旧程序和数据。新版本在首次运行时导入兼容的旧设置和绑定。确认读数正常后，在新版中按需开启自启。两版请勿同时采集。

旧版历史保持只读。为兼容早期 Rust 试用版，设置与新采样保存在 `%LOCALAPPDATA%\ATK_Pulse_Rust_Preview`。新版会合并显示匹配的历史，回退到 [Python V0.8.8](https://github.com/liaman-li/ATK-Pulse/releases/tag/v0.8.8) 时看不到 Rust 新增的记录。无需复制或覆盖 CSV。

## 如何看电量

- **电压估算**　ATK F1 V2 Ultimate 使用实测的 15 点电压曲线。补电初期电压可能突然上升，程序会暂缓更新估算并保留原始读数。满足满电条件或补电后电压稳定时恢复估算。仅切换有线、无线不会开启新周期。
- **固件原报**　没有适配电压曲线的型号显示设备上报的百分比。能读到电压不代表有相应的标定曲线。设备没有确认充电状态时显示 `unknown`。
- **无线静置**　疑似无线休眠时，依次等待 15 秒、60 秒和 5 分钟再试。持续半小时且已确认能监听对应鼠标活动时，改为每 15 分钟重试。移动鼠标可提前查询。接收器离线时每 30 秒检查一次。查询失败不会写入新的电量样本。
- **低电提醒**　在偏好设置中可点击「测试通知」。默认在全屏游戏、其他全屏应用和演示期间暂缓低电提醒。退出全屏后仍有有效低电读数才会提醒。可在偏好设置中关闭此选项。提醒后，电量达到阈值加 5 个百分点才会重新启用。例如阈值为 20% 时，恢复到 25% 后再次降至 20% 才会再次提醒。
- **历史趋势**　悬停可对照估算、固件百分比、原始电压和滤波电压。每日耗电参考包含休眠时间，周期满一小时且电量下降后才显示。

## 设备支持与验证范围

[设备注册表](data/device_registry.json) 包含 ATK、VXE、MAD 和 VGN 等设备。收录型号、已验证接口和已标定电量是三个不同概念。

| 型号或类型 | 支持范围 |
| --- | --- |
| ATK F1 V2 Ultimate | 2.4 GHz 接收器 `373B:11D9` 与 USB `373B:11E4`，支持关联与电压估算 |
| ATK X1 Ultimate | 社区验证无线 `373B:101B`，CompX CID 2 / MID 46。显示固件原报，有线 `373B:103D` 仍为目录记录 |
| ATK A9 Pro | USB `373B:112D` 和 8K Nano 无线 `373B:1178`，无线需先确认型号 |
| 其他已收录型号 | 仅在协议已启用并通过 HID 校验时尝试只读电量查询。待适配设备只做识别 |

项目的主要实机验证对象为 F1 V2 Ultimate。其他型号的社区记录反映对应接口的验证情况，详情见[开发与验收要求](DEVELOPMENT_REQUIREMENTS.md)。

## 导出与反馈

- 在「偏好设置 → 设备档案与维护」导出脱敏诊断 ZIP，用于[反馈设备支持情况](https://github.com/liaman-li/ATK-Pulse/issues/new?template=device_verification.yml)。
- 在历史页导出本周期 CSV，用于[提供标定样本](https://github.com/liaman-li/ATK-Pulse/issues/new?template=lut_calibration.yml)。请保留原始读数。
- 导出文件由你决定是否发送。完整历史 CSV 可能包含设备标识，不建议公开上传。分享诊断包或周期数据前请检查内容。

## 下载校验与本地构建

在下载目录打开 PowerShell，核对 SHA-256 与随附校验文件。安装了 GitHub CLI 时还可验证正式包的构建来源。

```powershell
Get-FileHash -Algorithm SHA256 .\ATK-Pulse-V0.9.1-win64.zip
gh attestation verify ATK-Pulse-V0.9.1-win64.zip --repo liaman-li/ATK-Pulse --signer-workflow liaman-li/ATK-Pulse/.github/workflows/release.yml --source-ref refs/tags/v0.9.1
```

源码构建需要 Windows x64、稳定版 Rust、MSVC C++ 构建工具与 Windows SDK。使用 PowerShell 7.2 或更高版本。

```powershell
cargo run --locked --release --bin atk-pulse-overview -- --demo
./scripts/build-portable.ps1 -Target x86_64-pc-windows-msvc -OutputDirectory ./dist/local
```

演示模式使用模拟数据。打包脚本会执行隔离测试，检查窗口、数据重开与导出，并下载和校验 V0.9.0 正式包做原目录覆盖验收。可用 `-BaselineZip` 指定该正式包的本地副本。重复构建请使用新的输出目录。

## 开源许可与致谢

由 [Liebe Kiana (@liaman-li)](https://github.com/liaman-li) 维护。项目免费开源，采用 [GNU GPL-3.0-or-later](LICENSE)。

- 感谢 NabuCasa、atk-f1-battery 与 VGN Hub 社区提供公开的 Nordic HID 协议研究资料。
- 感谢 [@MDCY9008](https://github.com/MDCY9008) 对 ATK A9 Pro 有线、8K Nano 无线和双口并存选路的适配与验证。[PR #2](https://github.com/liaman-li/ATK-Pulse/pull/2) · [PR #3](https://github.com/liaman-li/ATK-Pulse/pull/3)
- 感谢 [@fan2656226514fan](https://github.com/fan2656226514fan) 提供 ATK X1 Ultimate 无线接收器的脱敏实测数据。[Issue #4](https://github.com/liaman-li/ATK-Pulse/issues/4)
