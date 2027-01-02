# HyWoA

<p align="center"><img src="assets/logo.png" width="96" alt="HyWoA"></p>

**Windows 11 ARM64 本地 NPU 划词 / 截图翻译工具**

## 普通用户使用

### 这是什么

HyWoA 是一款 Windows 11 ARM64 划词翻译工具。在任意程序里选中文字后按 `Alt+F`，窗口会在鼠标旁弹出，用本地 Hy-MT3 模型在 Hexagon NPU 上直接翻译。

系统要求：Windows 11 ARM64，带 Hexagon NPU（骁龙 X 等）。

### 特点

- **本地 NPU 翻译**：Hy-MT3 GGUF 模型在 Hexagon NPU 上运行，不需要联网，也不用安装 GenieX。
- **选中即译**：划词全局热键默认 `Alt+F`，可在设置中修改。
- **截图翻译**：截图全局热键默认 `Alt+G`，可在设置中修改；框选屏幕区域后，内置 PP-OCRv6 small 识别文字并自动填入原文框，再开始本地翻译。OCR 在 `hywoa.exe` 的临时子进程中运行，识别完成后退出，不常驻占用内存。
- **拖拽文本即译**：把其他程序中选中的文字直接拖进主窗口，会替换原文框内容并自动开始本地翻译。
- **桌面体验**：托盘、置顶、自动换行、译后自动复制、浅/深色主题、点击窗口外隐藏。

### 怎么使用

1. **获取运行包**
   - 从 GitHub Releases 下载运行包（或使用作者提供的运行包），解压后应包含 `hywoa.exe` 和 `sdk\`。
- 普通用户不需要安装 Rust。
   - 如果 Releases 里暂时没有，可按下方「开发使用」自行构建。

2. **下载并放入模型**
   - 推荐使用 Q4_K_M 量化：

     | 模型 | 大小 | 推荐内存 |
     | --- | --- | --- |
     | `Hy-MT3-7B-Q4_K_M.gguf` | 5.15 GB（4.79 GiB） | 32 GB |
     | `Hy-MT3-1.8B-Q4_K_M.gguf` | 1.35 GB | 16 GB |

   - 7B 质量更好，1.8B 更快、占用更低。
   - 下载：7B [直链](https://huggingface.co/tencent/Hy-MT3-7B-GGUF/resolve/main/Hy-MT3-7B-Q4_K_M.gguf) 或 [国内镜像](https://hf-mirror.com/tencent/Hy-MT3-7B-GGUF/resolve/main/Hy-MT3-7B-Q4_K_M.gguf)；1.8B [直链](https://huggingface.co/tencent/Hy-MT3-1.8B-GGUF/resolve/main/Hy-MT3-1.8B-Q4_K_M.gguf) 或 [国内镜像](https://hf-mirror.com/tencent/Hy-MT3-1.8B-GGUF/resolve/main/Hy-MT3-1.8B-Q4_K_M.gguf)
   - 把 `.gguf` 放到运行目录的 `models\`；目录不存在就新建。
   - 文件名不限，模型名由 GGUF 元数据自动识别；有多个 `.gguf` 时使用最近修改的一个。
   - 模型不随仓库提供，也不提交到 Git。

3. **运行**
   - 双击 `hywoa.exe`。启动时会通过 UAC 请求一次管理员权限，用来拉起管理员后台；后台负责读取其他程序中的选中文字，普通权限的界面进程负责显示和接收拖拽。若取消 UAC，程序仍会以普通权限启动界面，但读取管理员程序选区需要重新启动并允许 UAC。
   - 在任意程序中选中文字，按 `Alt+F`，翻译窗口会出现在鼠标旁并使用 NPU 本地翻译。
   - 按截图快捷键（默认 `Alt+G`），拖动鼠标框选要翻译的屏幕区域，松开后会自动识别文字、弹出翻译窗口并开始本地翻译；按 `Esc` 或鼠标右键取消。划词和截图快捷键可在设置中分别修改，但不能相同。
   - 也可以把选中的一段文字直接拖进主窗口：原文框会被替换，并自动开始本地翻译。
   - 界面进程必须是普通权限：Windows 的 UIPI 会阻止普通程序向管理员窗口拖入文本，UIAccess 也不能解除 OLE 拖放的这个限制。把界面和选中文字读取拆开后，可以直接把文字拖进主窗口，同时 `Alt+F` 仍由管理员后台读取管理员程序的选区。
- 管理员后台不会显示窗口，只接受本机同一用户的命名管道请求；界面进程使用去掉管理员组、禁用特权的普通权限令牌。
- 左键点击托盘图标可以显示主窗口；在右上角「设置」里可以修改划词/截图热键、开启 DEBUG 等。
- 托盘菜单可以显示窗口或退出程序。

### 截图翻译怎么工作

- 两个全局热键由界面进程分别注册：划词默认 `Alt+F`，截图翻译默认 `Alt+G`，均可在设置中修改，且不能设为相同组合。
- 触发后界面先隐藏，再用 Win32 GDI 截取整个虚拟桌面并显示全屏框选覆盖层；选区内的原始像素会保存成 32 位 BMP。受 DRM 保护的窗口可能显示为黑色。
- 覆盖层只是一层半透明黑色遮罩；拖动时通过窗口区域把当前选区镂空，选区直接露出真实桌面，不再重绘截图预览，因此不会出现选区内容与位置错位。
- 主程序用同一个 `hywoa.exe` 启动 `--ocr-worker --stdin` 子进程，BMP 通过管道传入。子进程加载编译进 exe 的 PP-OCRv6 small 模型、识别文字并以 UTF-8 JSON 返回；识别完成后子进程立即退出，不常驻内存。
- OCR 模型和字典约 30 MB 会编进 Release exe；本机当前 Release 单文件约 61 MB（加入功能前约 9 MB）。
- 主程序把识别结果按从上到下的顺序拼接成原文，复用原有本地翻译流程，弹出窗口并开始翻译。OCR 子进程直接使用 crates.io 官方 `paddleocr_rs_onnx` 库的默认配置，识别会话池和线程数由库按机器 CPU 自动决定，不依赖本地修补或环境变量。
- 扩展/调试时可用 `HYWOA_TEST_SCREENSHOT=1` 直接触发截图链路，用 `HYWOA_TEST_SCREENSHOT_SELECT=x,y,w,h`（桌面物理像素）自动完成选区；`HYWOA_TEST_SCREENSHOT_DUMP=文件路径` 会保存选区 BMP。这些变量只用于测试。

## 开发使用

以下步骤面向从源码构建；普通用户直接使用上面的运行包即可。

### 环境

- Windows 11 ARM64，带 Hexagon NPU（骁龙 X 等）。
- Rust stable（MSVC）。
- Visual Studio Build Tools / Windows SDK。

### 构建

在项目根目录执行：

```powershell
.\build.ps1          # release
.\build.ps1 -Debug   # debug
# 或
.\build.cmd          # 等价于 .\build.ps1
```

构建输出：

- release：`target\release\hywoa\hywoa.exe`
- debug：`target\debug\hywoa\hywoa.exe`

脚本会把 exe 和 `sdk\` 同步到输出目录。当前 profile 没有 `models\` 时，会尝试从另一个 profile 硬链接；两边都没有只会警告，不会报错或自动下载。

图标资源：`assets/logo.png` 用于窗口与托盘图标，`assets/logo.ico` 用于 exe 的多尺寸图标资源；更换软件图标时请同时更新这两个文件。构建脚本通过 `embed_resource` 直接编译 `assets/hywoa.rc`，不再自动生成 ICO。

注意：

- 直接 `cargo build --release` 只生成 `target\release\hywoa.exe`，不会更新 `target\release\hywoa\`。
- 构建前先退出正在运行的程序，否则 exe/SDK 会被占用。
- `cargo clean` 会删掉 `target` 里的模型，先备份。
- release 清单是 `asInvoker`，但启动时由程序自己通过 UAC 拉起管理员后台，再创建普通权限界面进程。debug 不主动请求 UAC，直接以普通权限运行界面；手动以管理员身份运行 debug 版时会走相同的后台服务流程。release 如需临时跳过 UAC 联调，可设置环境变量 `HYWOA_NO_ELEVATE=1`，此时以普通权限界面直接运行。

### 放入模型

模型下载见上方「普通用户使用」。从源码构建后，把 `.gguf` 放到：

- release：`target\release\hywoa\models\`
- debug：`target\debug\hywoa\models\`

文件名不限；有多个 `.gguf` 时使用最近修改的一个；也可以用 `HYWOA_SDK_MODEL` 指定完整路径。模型文件不提交到 Git。

### 配置与日志

- 配置：`%APPDATA%\HyWoA\config.json`，首次启动自动生成；可用 `HYWOA_DATA_DIR` 改数据目录。
- DEBUG 日志：默认关闭。设置里勾选「DEBUG 模式（记录日志）」并保存后写入 `%APPDATA%\HyWoA\debug.log`。

### 目录

```text
src/        Rust 源码
ui/         Slint 界面入口、主窗口、设置页、托盘与 components/ 控件
assets/     软件图标、界面 SVG、README 截图、hywoa.manifest 与 hywoa.rc
sdk/        运行时 SDK（geniex.dll + llama_cpp）
ocr-models/ 编译进 hywoa.exe 的 PP-OCRv6 small 模型与字典
build.ps1   构建并同步运行时目录
build.cmd   build.ps1 的 CMD 包装
build.rs    用 embed_resource 嵌入图标与 release 清单
Cargo.toml
LICENSE
```

### 依赖

Slint、windows-rs、on-selected-text、arboard、ureq、serde，详见 `Cargo.toml`。

## 致谢

感谢 [腾讯混元翻译模型 Hy-MT3](https://huggingface.co/collections/tencent/hy-mt3) 和 [GenieX](https://github.com/qualcomm/GenieX) 提供的模型与本地 NPU 推理支持。

## License

MIT — see [LICENSE](LICENSE). UI built with [Slint](https://slint.dev) under the Slint Royalty-free License.

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)
