<p align="center">
  <img src="assets/icon_256.png" width="96" height="96" alt="FastTree Icon" />
</p>

<h1 align="center">FastTree</h1>

<p align="center">
  用 Rust 编写的轻量级、极致流畅的 Windows 磁盘空间分析器（类 WizTree）<br />
  <strong>NTFS <code>$MFT</code> 极速直读 + 扁平 Arena 内存结构 + 严格虚拟化 GPU 界面</strong>
</p>

<p align="center">
  <a href="https://github.com/lns567/fasttree/actions/workflows/ci.yml"><img src="https://github.com/lns567/fasttree/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/lns567/fasttree/releases/latest"><img src="https://img.shields.io/github/v/release/lns567/fasttree?label=release" alt="Latest Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT" /></a>
</p>

---

## 核心特性

- **双模式极速扫描引擎**
  - **NTFS `$MFT` 直读模式（管理员权限）**：无论是盘根（如 `C:\`）还是任意子文件夹（如 `C:\Users\Alice`），都直接以 16 MiB 三缓冲顺序读取卷设备 `$MFT`，结合 `rayon` 多核并行零分配解析（栈上 `[u16; 256]` UTF-16 解码），最后仅提取目标子树。
  - **Win32 高速并行遍历（自动回退）**：非管理员权限、非 NTFS 分区或路径命中重解析点（Junction / 符号链接）时无缝回退，基于 `FindFirstFileExW(FindExInfoBasic | FIND_FIRST_EX_LARGE_FETCH)` + `\\?\` 长路径前缀 + 无层间屏障的工作窃取并发遍历。
- **百万级文件依然丝滑不卡顿**
  - **扁平紧凑数据模型**：`Vec<Node>` + `u32` 索引 + 连续字符串池 `name_pool` + 扁平 CSR 子节点数组 `children_pool`，消除大量堆碎片与指针跳转。
  - **严格虚拟滚动**：无论扫出多少万甚至上千万个文件，界面每帧只绘制屏幕可见行。
  - **零同步 Shell 图标阻塞**：主线程绝不同步调用 `SHGetFileInfo`，改用按文件类别着色的轻量标识。
  - **缓存 + 像素级剪枝（LOD）Treemap**：布局仅在视口尺寸、聚焦目录或数据变更时重算；极小碎块自动合并为聚合块，单次绘制上限 5000 个矩形。
- **实用交互功能**
  - 快捷盘符按钮、选择任意文件夹、一键隐藏/显示色块图、一键「以管理员重启 (启用 MFT)」。
  - **大文件筛选视图**：按体积降序展示，关键词、最小体积（`>10MB` / `>100MB` / `>1GB`）和类型过滤全部在后台线程异步执行。
  - **双向联动与安全操作**：色块图悬停查看详情、单击联动定位文件树、双击目录深入钻取；右键支持在资源管理器中定位、复制完整路径、移入回收站（带二次确认）。
  - 单文件免安装，Release 体积约 **4.5 MB**。

---

## 架构一览

```text
src/
├── main.rs            # GUI 入口、Glow GPU 渲染初始化、内嵌窗口图标
├── app.rs             # 虚拟化文件树、异步大文件筛选、右键菜单与弹窗交互
├── model.rs           # 扁平 Arena / CSR 数据结构、迭代聚合、并行排序
├── treemap.rs         # Squarified Treemap 布局缓存与像素级 LOD 剪枝绘制
└── scanner/
    ├── mod.rs         # 盘符枚举、UAC 提权检测、MFT/目录遍历统一调度
    ├── mft.rs         # NTFS $MFT 直读、USA Fixup、Data Runs、多核并行解析
    └── walk.rs        # Win32 FindFirstFileExW(LARGE_FETCH) 并行目录遍历
examples/
└── bench.rs           # 命令行扫描基准测试工具
```

---

## 实测性能参考

在普通用户权限下（仅 Win32 并行遍历回退模式）实测：

| 扫描目标 | 文件 / 目录数 | 总大小 | 耗时 |
| :--- | :--- | :--- | :--- |
| 开发工作区目录 | 170,867 / 25,447 | 20.17 GB | **0.99 s**（读 0.98 s + 建树/排序 **0.01 s**） |
| 用户主目录 | 6,622,673 / 1,020,769 | 584.82 GB | **50.60 s**（读 49.97 s + 建树/排序 **0.63 s**） |

> 在**管理员权限**下命中 **NTFS `$MFT` 极速直读**模式时，扫描速度可进一步提升一个数量级。状态栏会分别显示「读/解析」与「建树/排序」耗时。

---

## 直接下载（推荐）

前往 [Releases 页面](https://github.com/lns567/fasttree/releases/latest) 下载最新版本（Windows 10/11 x64，绿色免安装）：

- **`FastTree-vX.Y.Z-windows-x86_64.exe`**：单文件直接运行
- **`FastTree-vX.Y.Z-windows-x86_64.zip`**：便携压缩包（含 EXE、README、LICENSE）
- **`SHA256SUMS.txt`**：文件完整性校验哈希

> 建议启动后点击右上角 **「以管理员重启 (启用 MFT)」**，即可在任意 NTFS 盘根或子目录享受 `$MFT` 极速直读。

---

## 构建与运行

### 环境要求
- Windows 10 / 11 (x64)
- Rust 工具链（`x86_64-pc-windows-msvc` 或 `x86_64-pc-windows-gnu`）
  - 若使用 GNU 工具链并希望嵌入 EXE 图标，需安装 MinGW-w64（`windres` 可在 `PATH` 或 winget WinLibs 默认目录中自动发现；若未找到会自动跳过图标嵌入并继续编译）。

### 编译与运行

```bash
# 运行单元测试
cargo test

# 编译 Release 版本（生成 target/release/fasttree.exe）
cargo build --release --bin fasttree

# 运行命令行扫描基准测试
cargo run --release --example bench -- "C:\path\to\folder"
```

### 自动化发版（GitHub Actions）

仓库已内置 [CI Workflow](.github/workflows/ci.yml) 与 [Release Workflow](.github/workflows/release.yml)：
- 推送或 PR 到 `main` 分支时，自动在 `windows-latest` 执行单元测试与 Release 构建验证。
- 推送 `v*` 标签即可自动测试、编译（含内嵌应用图标）、打包 EXE/ZIP、生成 `SHA256SUMS.txt` 并发布 GitHub Release：

```bash
git tag -a v0.1.1 -m "FastTree v0.1.1"
git push origin v0.1.1
```

---

## 为什么不会像传统工具那样卡顿？

传统工具在扫描完数百万文件后容易“未响应”，核心瓶颈通常不在编程语言本身，而在主线程阻塞：
1. 同步调用 Windows Shell API 提取文件图标/缩略图/网盘状态角标；
2. 逐个绘制数十万个微像素级 GDI Treemap 色块；
3. 海量散落堆对象造成排序与筛选时的缓存未命中。

FastTree 通过 **扁平 Arena/CSR + 全异步过滤 + 严格虚拟化 UI + GPU 绘制 + Treemap LOD 剪枝** 从架构层面彻底规避了这些问题。

---

## License

[MIT License](LICENSE) © 2026 lns567
