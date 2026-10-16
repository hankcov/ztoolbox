# 🧰 ztoolbox

![Platform](https://img.shields.io/badge/platform-Windows-blue.svg)
![Tauri](https://img.shields.io/badge/Tauri-2-24C8DB.svg)
![Rust](https://img.shields.io/badge/Rust-edition%202021-orange.svg)

**ztoolbox** 是一个 Windows 桌面工具箱。它**不是贴边隐藏、也不是 AppBar**，而是屏幕最上层一个**竖向小胶囊（48×160）+ 一个按需弹出的面板窗口**——不占工作区，不挤任务栏，随点随用。

技术栈：**Tauri 2 + 零依赖原生 Win32 FFI**，前端是**原生 HTML/JS**（没有 React、没有打包器）。

---

## ✨ 功能

- 🖥️ **系统监控** — 胶囊三行实时显示 CPU 占用 / 内存占用 / 已用量。
- ⭐ **收藏夹** — 面板内增删改查。
- ✅ **待办** — 按天保存，完成的条目自动划线。
- ⏱️ **计时器** — 倒计时；**计时中胶囊横置为 160×48**，到点通知 + 声音。
- 📅 **日历清单** — 列表面板（一页恰好 3 张，点卡就地展开当天日报）⇄ 整月视图（周一起头、休/班徽标、节日/节气/农历、日报圆点、今天描边，点格子跳回列表定位该天）。内置**农历 2024–2028**、**二十四节气**、**2025/2026 国办休假安排**；范围外的年份自动降级提示「该年放假安排未内置」。
- 🌐 **外部网页窗口** — 面板标题栏 🌐 打开独立窗口（1280×900），**复用同一个 WebView2 profile**，跨重启保留站点登录态（不设独立数据目录、不开隐身）。
- 📌 **面板钉住** — 钉住后失焦不再自动隐藏。
- 📱 **浏览器「手机 UA」** — 网页窗口原生菜单栏切换 `☐桌面 / 手机▸(Chrome·Android, Safari·iPhone)`；切换即按 390×844 / 1280×900 重建窗口。
- 🎨 **外观** — 深色蓝调一体 + 渐变胶囊 + 透明度滑条；焦点环、3:1 控件描边、11/12/14/15px 字号标尺、数值等宽字体、无障碍名、`prefers-reduced-motion`。
- 🖼️ **多屏感知** — 位置按所在屏幕的工作区夹取，面板按左右剩余空间自动选边。
- 🪟 **面板失焦自动隐藏** — 面板 440×680，失焦即隐（📌 钉住时例外）。
- 🔕 **开机自启 + 托盘** — 启动**无控制台黑窗**，退出走托盘。

---

## 🖱️ 交互

| 操作 | 结果 |
| :--- | :--- |
| **单击胶囊** | 开 / 关面板 |
| **拖动胶囊** | 移动位置（自动夹进当前屏幕工作区） |
| **`✕` / `Esc`** | 关闭面板 |
| **面板失焦** | 自动隐藏（除非已 📌 钉住） |
| **⚙** | 网页地址、透明度、AI 用量源 |
| **🌐** | 打开外部网页窗口（复用登录态） |
| **网页窗口菜单栏** | 桌面 / 手机 UA 切换 |

---

## 🚀 构建

```bash
cd app
cargo build --offline      # 首次若没有离线缓存，去掉 --offline
```

产物：`app/target/debug/ztoolbox.exe`

**运行环境**：Windows 10/11 + WebView2（Win11 自带）+ Rust 工具链（edition 2021）。

> 构建前请先退出正在运行的实例（Windows 无法给运行中的 exe 重新链接）：
> ```powershell
> Get-Process ztoolbox -ErrorAction SilentlyContinue | Stop-Process -Force
> ```

### 为什么依赖这么少

运行时依赖只有四个：`tauri`(feature `tray-icon`) / `serde` / `serde_json` / `reqwest`。

系统指标、窗口拖拽、多屏工作区、失焦检测、剪贴板、原生菜单**全部手写 `user32` / `dwmapi` / `kernel32` FFI**，所以不需要任何额外 crate。
另外刻意**不引入需要 C/汇编工具链的 crate**（如 `ring`，`reqwest` 也因此走 `native-tls` / SChannel 而不是 `rustls`）。

---

## 📂 项目结构

```text
ztoolbox/
├── app/
│   ├── src/
│   │   ├── main.rs        # 窗口、Win32 FFI、胶囊 / 面板 / 气泡、自检缝
│   │   ├── appearance.rs  # 外观（透明度）读写
│   │   ├── favorites.rs   # 收藏夹
│   │   ├── todos.rs       # 待办
│   │   ├── timer.rs       # 计时器
│   │   ├── calendar.rs    # 农历 / 节气 / 节日 / 休假表
│   │   ├── daily.rs       # 每日日报
│   │   ├── web.rs         # 外部网页窗口 / cookie 复用 / 手机 UA
│   │   └── raytoken.rs    # RayToken 用量（接口暂不可用，当前未启用）
│   ├── ui/
│   │   ├── index.html     # 48×160 胶囊
│   │   ├── panel.html     # 面板（6 个 tab + 设置弹层）
│   │   ├── toast.html     # 通知气泡
│   │   └── main.js
│   ├── capabilities/default.json   # Tauri ACL
│   ├── gen/schemas/                # Tauri ACL schema（刻意提交）
│   ├── icons/
│   ├── build.rs
│   ├── Cargo.toml · Cargo.lock
│   └── tauri.conf.json
├── .gitignore
└── README.md
```

---

## ⚙️ 数据文件

全部落在 `%APPDATA%\com.ztoolbox.app\`，都是纯 JSON，可直接备份或删除：

| 文件 | 内容 |
| :--- | :--- |
| `todos.json` | 待办（按天） |
| `daily.json` | 日历日报（key = `YYYY-MM-DD`） |
| `favorites.json` | 收藏夹 |
| `appearance.json` | 外观设置 |
| `web.json` | 外部网页窗口地址（正常态不存在） |
| `capsule-position.txt` | 胶囊左上角坐标 |

---

## 🧪 自检

程序内置一组自检缝，用环境变量开启，跑完自行退出并在 stdout 打印 `[... VERDICT]`：

| 变量 | 覆盖内容 |
| :--- | :--- |
| `ZT_SECS=n` | 胶囊尺寸 / 位置 / 像素 / 帧数，`n` 秒后自退 |
| `ZT_SIM=1` | 合成鼠标输入（拖动 / 点击 / 面板显隐） |
| `ZT_GO=1` · `ZT_THEME=1` · `ZT_TIMER=1` | AI 用量 · 外观 · 计时器 |
| `ZT_FAV=1` · `ZT_TODO=1` | 收藏夹 · 待办 |
| `ZT_CAL=1` | 日历（农历 / 节气 / 休假 / 日报 / 视图切换） |
| `ZT_WEB=1\|2\|3` | 网页窗口 / cookie 复用 / 📌 钉住 / 手机 UA |

> 常驻模式自己不写日志文件，需要**重定向 stdout**：
> ```powershell
> Start-Process -FilePath .\ztoolbox.exe -RedirectStandardOutput resident.log
> ```

---

## 📄 开源协议

尚未指定。若需开源请补充 `LICENSE`。
