# 云记事 · Windows 端

云记事是一款本地优先的笔记应用，手机端是鸿蒙原生 App，本仓库是配套的 Windows 桌面端（当前版本 **1.8.8**）。
两端在**同一局域网**内直接互传笔记文件，不需要自建服务器、不需要注册账号。

## 功能

- **文字笔记**：多页记录，随时编辑保存，支持分组管理
- **手写笔记**：鼠标 / 数位笔书写，多页、撤销、适应画面；可查看手机端手写并整页缩放
- **图片 / 语音笔记**：导入图片与音频，保存原图及附言；内置图片查看与音频播放控件
- **识图取字**：端侧识别图片文字，可存为笔记
- **分组 / 历史 / 回收站**：长按或右上角「管理笔记」移动、复制到分组；记录新建、修改、移动、删除等操作；支持多选批量删除与恢复
- **来源分区**：「全部 / 本机 / 云空间」分栏查看，每条笔记标注来源；「未分组」中的云端内容默认折叠，优先管理本机笔记
- **云端只读下行**：从官方云空间拉取笔记、附件与删除变更；本机自建内容始终保留，本地删除与编辑不回写云端
- **局域网双向同步**：手机与电脑在同一网络时自动发现并互传；也可手动填写电脑 IP 同步
- **关于页**：功能一览、来源说明、版本信息

## 安装使用

1. 从 Releases 下载 `云记事_x.y.z_x64-setup.exe`
2. 双击安装（会请求管理员权限，用于写入 Program Files 并放行防火墙）
3. 安装完成后从开始菜单或桌面快捷方式启动

安装程序会自动添加 Windows 防火墙入站规则（TCP 8787，`profile=any`），
**不需要手动运行任何 .bat**。卸载时会自动删除该规则。

如果使用绿色版 exe（未安装），首次启动会弹窗询问是否放行防火墙，
点「确定」后在系统 UAC 弹窗里选择「是」即可；也可以随时点界面左下角的
「🛡️ 防火墙放行」重试。

## 从源码构建

### 环境

- Windows 10 LTSC 2021 及以上
- [Rust](https://rustup.rs)（MSVC 工具链）
- Visual Studio Build Tools 2022，勾选「使用 C++ 的桌面开发」
- Node.js 18+
- WebView2 Runtime（Win10 LTSC 2021 通常自带）

### 构建

```bat
npm install -D @tauri-apps/cli@latest
npx tauri build
```

产物：

- 安装包：`src-tauri\target\release\bundle\nsis\云记事_1.8.8_x64-setup.exe`
- 绿色版：`src-tauri\target\release\harmonynote-windows.exe`

开发调试：

```bat
npx tauri dev
```

## 数据位置与隐私

笔记保存在 `%APPDATA%\com.harmonynote.desktop\notes\`，每条笔记是一个 `.json`，
手写笔迹、图片、音频等附件是同目录下的配套文件。界面里有「打开笔记目录」按钮。

> 该目录名沿用了旧标识，**不要随意修改 `identifier`**，否则已有笔记会“消失”（实际是换了目录）。

会话凭据若选择记住，仅使用 Windows DPAPI 加密保存在本机 `%APPDATA%\com.harmonynote.desktop\cred.bin`，
不写入版本库、不外传至任何第三方服务；需要变更云端原件时可通过界面跳转至官方云空间网页操作。
`cred.bin`、`*cookie*.txt`、`hwcloud-export/` 等已加入 `.gitignore`。

## 与手机端的约定

| 项目 | 值 |
|---|---|
| 端口 | TCP 8787 |
| 发现方式 | mDNS `_harmonynote._tcp`，服务名带本机 IPv4 |
| 接口 | `GET /api/ping`、`GET /api/notes`、`GET/PUT/DELETE /api/files/:name`、`GET /api/tombstones` |
| 冲突 | 版本号高者胜；PUT 版本低于现有文件时返回 409，避免旧副本覆盖新内容 |
| 删除 | 写入墓碑 `_tombstones.json`，同步时按墓碑清理对端副本 |

手机端发现不到电脑时，可在手机 App 里手动填写电脑界面左上角显示的 `IP:8787`。

## 代码结构

```
ui/                        前端（原生 HTML/CSS/JS，无打包步骤）
  index.html
  app.js
  style.css
src-tauri/
  src/main.rs               HTTP 服务、mDNS 广播、笔记文件读写、防火墙命令
  src/cred.rs               会话凭据本机加密存储（DPAPI）
  src/browser_login.rs      独立浏览器配置与本地调试通道登录检测
  src/hwcloud.rs            云空间只读下行、附件解析与增量同步
  nsis/installer-hooks.nsh  安装/卸载时自动放行/移除防火墙规则
  tauri.conf.json
```

## 常见问题

**手机提示连不上 / 同步 0 条**
先看电脑端界面左上角是否显示 `IP:8787`、`sync-line` 是否显示手机连接过。
确认手机与电脑在同一 Wi-Fi（或手机热点下电脑已连入），并检查防火墙规则
`CloudNote-LAN-8787` 是否存在。

**手机发现不到电脑（但同一网络）**
部分路由器/AP 开启了客户端隔离或屏蔽组播，mDNS 会失效。
此时在手机 App 里点「用 IP 同步」，填入电脑界面显示的 `IP:8787` 即可，地址会记住。

**端口被占用**
界面会显示「端口 8787 被占用」。关闭占用该端口的程序后重启本应用。

**SmartScreen 提示“未知发布者”**
未购买代码签名证书时会出现，点「更多信息 → 仍要运行」即可。
