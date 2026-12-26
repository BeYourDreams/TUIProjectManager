# TUI 项目管理器

一个 Windows GUI 项目启动器：在一个窗口里管理你的项目列表，并在内嵌的终端页签中于各项目目录运行 TUI 程序（nvim / lazygit / htop / cmd / bash 等）。

![egui](https://img.shields.io/badge/UI-egui%2Feframe-orange)
![Rust](https://img.shields.io/badge/Rust-1.97-blue)
![Windows](https://img.shields.io/badge/Platform-Windows%20x64-lightgrey)

## 功能

- **项目列表**：左侧选择项目 → 点击「启动」在内嵌终端页签中运行配置的 TUI 命令。
- **添加项目**：支持名称 + 路径（原生文件夹选择窗口「浏览…」），名称留空时自动用路径最后一段。
- **项目管理**：重命名 / 改路径 / 删除，配置自动保存到 exe 同级的 `config/config.json`。
- **多 TUI 命令**：在「设置」中可配置多个命令（nvim / lazygit / cmd …），点选其中一个作为启动命令；pi / opencode 自动安装装好后也会自动加进这个列表，设置页里还有「↺ 自动补齐」把「工具更新路径」扫到的 pi / opencode 一并加进来。
- **内嵌终端**：多页签并排，退出时记录打开中的页签目录，下次启动自动恢复。
- **深浅主题**：右下角一键切换，暗色 TUI 输出自动映射为浅色主题可读配色；原生标题栏固定黑色（DWM），不随深浅切换。
- **复制粘贴**：右键弹菜单（复制 / 粘贴 / 清空输入），不再右键直接粘贴以免误触；Ctrl+C 只做复制选区（`0x03` 永不写进 PTY，所以无选区时也不会发 SIGINT）；多行粘贴支持括号粘贴（应用按字面插入）或转 `\r`（shell 逐行执行）。
- **快捷键拦截**：设置页「⌨️ 快捷键拦截」可自由录入需要拦截的终端按键组合（点「录制」后按键即录入），命中的组合**不会写进 PTY**。默认拦截 `Ctrl+C` / `Ctrl+D`（pi 里 `Ctrl+D` 会强关终端；shell 里是 EOF）。精确匹配修饰键：多一个或少一个修饰键都不算命中。
- **拖文件/粘贴文件到终端**：从资源管理器拖文件进终端，或复制文件后 `Ctrl+V` / 右键「粘贴」，把文件的**相对路径**（相对会话目录）粘贴到输入行；目录外的文件保留绝对路径，含空格的路径自动加引号。（纯文件剪贴板时 egui 根本不产粘贴事件——事件流里既没有 `Event::Paste` 也没有 `Event::Key`——所以文件粘贴是靠**物理 V 键按住 + Ctrl**（`GetAsyncKeyState(VK_V)`）认手势的：只有这一个组合会粘路径，切页签的 `Ctrl+Tab` 等其它 Ctrl 组合一律不认。）
- **页签右键菜单**：页签上右键可「复制页签」（用相同目录与启动命令再开一个独立页签）、「打开目录（资源管理器）」「在 VS Code 打开」（依赖 `code` CLI 已加入 PATH）。
- **页签崩溃隔离**：单个页签渲染崩溃会被 `catch_unwind` 捕获并关闭，弹窗询问是否重新打开，不影响其他页签与整个软件。
- **滚动查看历史**：滚轮**一格 = 一次翻页**（与 PageUp/PageDown 同量；按原始档位计数，
  不做平滑拖尾），左键拖拽选择文本；全屏 TUI（opencode /
  jcode 等）的滚轮作为真实滚动事件转发给应用（SGR/X10 编码自动匹配，无鼠标
  上报的备用屏应用译成 PgUp/PgDn），不缓存任何内容——单文件内置新版 ConPTY
  （Win10 内置老版会吞掉鼠标模式声明、改写 SGR 序列导致转发失效），首次运行
  解包到临时目录。触摸板是连续位移：主屏按行滚（备用屏每帧至多一次翻页）。
- **检查更新**：启动检查一次，此后按设置页「🔄 自动检查更新」的间隔（`settings.update_check_interval_minutes`，默认 60 分钟，范围 1~1440）自动检查一次 GitHub Release 版本；新开页签不再触发检查（原来是「用得越勤查得越勤」）。设置页可勾选「自动下载更新」（`settings.auto_download_update`，默认开）：发现本软件 / pi / opencode 有新版本（或 pi / opencode 未安装）时自动下载安装，无需手动点「⬇ 下载 / ⬇ 安装」
只有网络类失败才按节奏重试；自更新下载**封顶 5 次**（退避 3s→6s→12s→24s→30s，可随时按「✕ 取消」即刻收手），不再无限重试；重试期的状态栏文案**不复位** `downloading` 状态（复位会让「✕ 取消」按钮消失，而下载线程还在后台重试 → 用户按不到停止，这就是「下载重试被无限循环无法停止」的成因）。
  查找顺序：**本软件 exe 所在目录**（运行时由 `current_exe()` 得出，不硬编码，即「打开软件目录」看到的那层）→ 该目录下的同名子目录（`pi\pi.exe`，pi 目录安装的常见摆法）→ 设置页里配置的额外路径（exe 完整路径或目录均可）→ PATH（可在设置页关掉）。全局安装那份仍作兜底。上述同级目录路径会在启动时自动写进 `settings.tool_paths`，各机器各存一份。
全部静止时自动降到 500ms 慢心跳省电（不再恒定满帧空转）；**窗口不在前台时一律慢心跳**（画面没人看，且这一档正是悬停激活发生的时刻——后台高帧率重绘既是白烧 CPU，也是「鼠标移入激活窗口」迟滞的干扰源）。

## 使用

直接运行 `tui-project-manager.exe`（Release 构建无需额外依赖，双击打开 GUI，无命令行窗口）。

### 首页

| 按钮 | 说明 |
| --- | --- |
| `＋ 添加` | 添加项目（名称 + 路径 + 浏览…） |
| `▶ 启动 (内嵌页签)` | 在项目目录运行当前选中的 TUI 命令 |
| `重命名` / `改路径` / `删除` | 管理选中项目 |
| `⚙ 设置`（**右下角一颗常驻按钮**，不是页签） | 点开一个浮层窗口：配置 TUI 启动命令（可添加多个、选择一个）、查看配置文件路径；内容超出一屏时出滚动条，配置被本程序别处改动（如自动安装后新增启动命令）时本页热更新 |
| 设置窗口本体 | **不默认打开**（启动时收起）；拖顶部标题栏「⚙ 设置」可移动，点标题栏右端 `❌` 关闭，再点右下角按钮也能收起/重开；位置记在 `settings.settings_win_pos`，没拖过就贴右下角并随窗口缩放跟随，拖过就钉住（窗口缩小/换显示器后被夹回可视区并落盘）；设置页「🪟 本窗口」里有「⌂ 回到右下角」 |
| 设置页顶部那一行 | `🔄 检查更新`（同时检查 pi / opencode）/ 深浅色（深色 → 浅色 → 跟随系统 轮转）/ `📂 打开用户目录` / `📂 打开软件目录`。原先这四项在状态栏右下角「⋯ 更多」弹层里，那个按钮与弹层已删（状态栏现在只剩一条消息） |
| 设置页「工具更新路径」 | pi / opencode 的查找位置（exe 完整路径或目录，✅/⬜ 标存在与否，可添加/移除/打开）+ 切换是否扫 PATH；启动时自动补齐本软件同级目录下的默认项 |
| 设置页「供应商配置」 | 三个页签：pi（`~/.pi/agent/models.json`）/ oh-my-pi（`~/.omp/agent/models.yml`）/ opencode（`~/.config/opencode/opencode.json`），可增删供应商与模型、改 baseUrl/apiKey |
| 设置页「🚦 页签状态」 | 「判完成延迟」：设置页以**秒**输入（可两位小数，1.00 ~ 300.00，默认 3.00，支持 ±1 秒），内部存为 `settings.done_quiet_ms`（毫秒）。屏幕静止满这个时长才判完成、才亮 ✅，在此之前一律 🔄。它是「谎报完成」与「✅ 迟亮」之间唯一的旋钮 |
| 设置页「🔄 自动检查更新」 | 「自动下载更新」勾选框（`settings.auto_download_update`，默认开）：开则本软件 / pi / opencode 发现新版本（或 pi / opencode 未安装）即自动下载安装，关则只提示由你手动下载；「检查间隔」以**分钟**输入（默认 60，范围 1 ~ 1440，支持 ±10），内部存为 `settings.update_check_interval_minutes`。启动时检查一次，此后按这个间隔静默检查 GitHub Release 新版本（结果只进状态栏，不弹窗）；手动点「🔄 检查更新」会重置计时 |


### 终端页签

| 操作 | 功能 |
| --- | --- |
| `滚轮` | 翻看滚动缓冲（历史输出），一格 = 一次翻页（触摸板按行）；全屏 TUI 下转发真实滚动事件给应用处理 |
| `左键拖拽` + `右键` | 选中 → 右键复制 |
| `右键` | 弹出菜单：复制选中文本 / 粘贴 / 清空输入（清空等效按住退格清除全部内容） |
| `页签右键` | 弹出菜单：复制页签 / 打开目录 / 在 VS Code 打开 / 重启 / 关闭 / 切换启动命令 |
| `Ctrl+C` | 只复制选区（无选区时静默无动作）；**不会**向终端发 SIGINT（`0x03` 永不写进 PTY） |
| `Ctrl+D` | 默认拦截，不写进 PTY（防 pi 里强关终端 / shell 里 EOF）；可在设置页移除 |
| `Ctrl+V` / `Ctrl+Shift+V` | 粘贴（多行自动处理换行；剪贴板中是文件时粘贴文件相对路径，手势靠物理 V 键认，只认这一个组合） |
| `拖放文件到终端` | 把文件相对路径（相对会话目录）粘贴到输入行 |
| `Tab` / `Shift+Tab` / `方向键` / `Esc` | 原样转发给终端程序（斜杠命令补全、命令历史、取消输入）；终端聚焦时键盘焦点锁在终端，不做 egui 焦点遍历 |
| 其余 Ctrl 组合（含 `Ctrl+Z` / `Ctrl+Shift+Z`） | 默认一律发标准控制码原样转发（字节流表达不出 Shift，故 Ctrl+Shift+Z 与 Ctrl+Z 同为 `^Z`）；可在设置页「⌨️ 快捷键拦截」里把任意组合键加入拦截列表（命中后不写进 PTY） |
| `❌`（页签右侧） | 关闭会话（`🏠 首页` 是常驻页面，没有 ❌，不可关）。旧版那个又小又细的 `×`（U+00D7）换成了 `❌`（U+274C）：**前面固定留一格空格**（标题最后一个字不再贴着关闭键，想点关闭不会点到标题、想点标题不会误关），**命中区还比字形大一圈**（左右各外扩 4px、上下撑满行高，整块页签右下角都算关闭） |
| `双击页签正文` | 快速关闭：已退出的会话直接关，仍在运行的会话先弹窗确认（关闭会终止其中的进程） |
| 滚轮（指针落在页签栏那一行） | 一格切一个页签，**含 `🏠 首页`**（在整条页签栏上循环）；切到后自动把该页签带回视野。横向查看过多页签仍用两端 `◀` / `▶` 按钮 |
| `◀` / `▶`（页签区两端） | 页签放不下时在视口两端**各留一个按钮位**（占布局位，不叠在页签上，页签正文不会被遮住），点一下翻大半屏；滚到头的那一端变灰且点不动，槽位仍保留（否则页签会在指针底下跳一下） |

页签运行状态（🔄 / ✅ / 空 / ❌）仅按**屏幕可见格变化**判定（`update_done_states` + `tab_icon`，纯画面对比）：最近屏幕**任一可见格**变过（含单格 spinner/进度动画，含采样别名）即刷新活动时间戳，距今 < `settings.done_quiet_ms`（默认 3s，可在设置调）→ 🔄；静满门槛且有内容、未查看 → ✅；零变化/零输出/已查看 → 空；进程退出 → ❌。整屏重画同样的字（转义重绘）与 resize 不算变化。网络请求等等待场景只要画面有单格动画即可保持 🔄；代价是 1Hz 时钟/秒表这类持续小刷新会常驻 🔄，而真·无任何画面变化的静默等待会在门槛后判完成。（早期曾接过 agent 权威状态源，后因不稳/耗时移除，见 `63f1756`；进程树 CPU 通道因误判更多已移除。）

**为什么 🔄 与 ✅ 共用同一道静默门槛**：agent 回合**中途**的静默（按下回车到首个 token 到达、跑一条不出字的命令、工具执行期 TUI 只在有变化时重绘）与“任务真的跑完了”在屏幕上**不可区分**，只能整体后延一段时间才判完成——代价是真跑完时 ✅ 迟亮（方向的迟滞远比谎报完成可接受）。门槛即 `settings.done_quiet_ms`（默认 3s），可在设置页按自己手上 agent 的节奏调。

判据里的“输出”只看**可见格字符**的变化（动画分类器只用于字节分类，不参与状态判定）。任意 ≥1 格变化刷 `last_screen_change_ms`（页签 🔄/✅ 只看它）；成规模变化（≥4 格）另刷 `last_content_ms` 并把 `output_count` 顶到 ≥1（“任务完成”闪烁提醒的门槛由它管）。两者取最新 = `Session::last_activity_ms()`，判完成只看它；图标是**每秒才重算一次**的快照（`STATE_CHECK_MS`）。

由此带来一条固有边界：**「任务完成」的提醒默认启用（系统通知 + 任务栏闪烁，可在设置页「🔔 提醒」分别关掉）**，靠

另一条固有边界：**每秒跳一格（1Hz）的画面刷新与秒表/时钟在屏幕上不可区分**。只要它在变，页签就会保持 🔄；若其刷新间隔超过静默门槛，可能提前判完成——纯屏幕启发式只能按“有没有可见变化”判断。

该门槛同样不是万能的：**屏幕静默超过门槛**仍会被判完成（例如画面完全不动的等待/挂起/等输入）；若任务期间有单格动画则会持续保持 🔄。只能靠调门槛在「谎报完成」与「✅ 迟亮」之间取舍——设置页「🚦 页签状态」的「判完成延迟」（秒，1.00 ~ 300.00，默认 3.00；内部存为 `settings.done_quiet_ms` 毫秒）。

**后台页签不刷新导致的状态误判**（已修，两条各自独立的成因）：

① **resize 凑出来的整屏假变化**：后台页签的画面不渲染（`show_terminal` 只在当前页签上跑），但 reader 照旧在跑、照样逐块比对可见格。窗口一改大小（切页签/拖窗口都会 resize），格子重排后新旧字符序列**逐位不可比**，旧实现按「尺寸变了 → 整体按变化算」返回全屏格数当 diff —— 必然 ≥4 格，于是**每个**后台页签同时被刷 `last_screen_change_ms` 与 `last_content_ms`：集体亮 🔄 挂满一个静默门槛，而画面其实一个字都没多出来。修法：`diff_screen_cells` 把「长度不同」这一路标成 `resized`，`stamp_screen_activity` 据此**一个时间戳都不刷**（静止的页签就是静止的，resize 不改变这一点）。

② **切回前台时的时间戳对账**（已删）：老实现切回那一刻把 `last_screen_change_ms` 顶到当前时刻（`sync_screen_stamp`），防的是「拿后台攒下的陈旧时间戳直接判完成」与「resize 假变化被记成刚变过」。后一条已被 ① 的 `resized` 分支根治；前一条的代价是**切回后必挂一个门槛期的 🔄**，易造成切页误判。现在整段对账删掉：后台期间 reader 照跑、时间戳照刷，状态以实际画面变化为准。

③ **首块输出与「输出自己推视口」都不算变化**：`diff_screen_cells` 原先在 `prev` 为空（会话首块）时按「长度不同 = resize」处理 → 一个时间戳都不刷，新页签/恢复页签起手就落进 ✅/空；另外旧实现只要 `display_offset` 变了就当「用户滚轮」，但后台输出把视口推到底同样会改 offset —— 那一整帧的屏幕变化被整段吞掉。修法：空 `prev` 时按「整屏变了」算（`resized=false`）；滚动判据改用读循环里 `TermCommand::Scroll` 的 `user_scrolled` 标志，只有真用户滚动才跳过记账。顺带：任一真实屏幕变化（`diff>0` 且非 resize）都重置 `has_been_viewed`，含动画/进度类输出——否则 `viewed` 一直为 `true`，跑完只显示空、永不亮 ✅。

**刷新状态（🔄/空）按页签**此刻**的实际状态判**：图标码本是 `STATE_CHECK_MS=1s` 才重算一份的采样，采样之后屏幕又变过（或又停够门槛）的那半拍，快照是陈的。故渲染路径每帧用实时时间戳再跑一遍同一套判据（`live_icon_code`）：屏幕刚变过就升 🔄，已停够门槛就落回 ✅/空——同判据同输入，所以不会与「任务完成」通知打脸（通知读的是那份 1s 快照）。

页签底色分深浅两套（`ClientApp::tab_bg`）：**浅色**用 egui 的选中色（`from_gray(176)`），深浅一致；**深色**不用浅灰（浅灰块在 32,32,32 的面板底上刺眼），改成深蓝填充 `rgb(41,66,104)`（配白字约 10:1 对比度）并在页签底部加一条 2px 亮蓝下边线 `rgb(116,170,255)`（`ClientApp::tab_accent`，两端各留 8px，不顶到页签角、不压标题文字）——底色 + 下边线双重提示才够醒目（旧版只有 `rgb(42,44,52)` 与面板底色差十级灰，深色下肉眼分不出选中页签）。悬停仍用中性灰 `rgb(58,60,70)`，刻意不偏蓝，好让选中态的蓝明显是另一个色族。

- **「运行结束」始终提醒**：它的判据是子进程真的退出（`try_wait`），权威而非启发式。
- **两条提醒共用「系统通知 / 任务栏闪烁」两个开关**（`config::Settings::notify_toast` / `notify_flash`），设置页可各关一个；全关只剩 ✅ 图标。
- **页签 ✅ 图标始终照旧**：它是给眼睛看的、刷新一眼就过去，误判的代价与系统通知不是一个量级。

提醒另有 `watched()`（当前页签**且**应用在前台）管"正盯着不打扰"：应用失焦时当前页签不再豁免 → 失焦期间跑完会亮 ✅、并按开关提醒；

## 配置

配置自动保存到 exe 同级的 `config/config.json`，首次运行会自动生成。

```json
"tui_commands": ["nvim", "lazygit", "cmd"],
    "tui_command": "nvim",
    "history_lines": 500
  }
}
```

`settings.history_lines`：终端回看历史行数上限（100..=5000，默认 500）。每行 ≈ 32B/格，120 列时 500 行 ≈ 1.9MB/页签，按需调大（如 2000 ≈ 7.7MB）。

`settings.tui_commands`：启动命令列表。**添加 / 改名 / 加载时都先按等价键判重**（去首尾空白与引号 → 取命令本身 → 取路径末段文件名 → 去 `.exe` → 小写），所以 `nvim`、`NVIM`、`nvim.exe`、`D:\Tools\nvim.EXE` 视为同一条，不会重复入列；输入框边输边标黄提示「已存在」，点添加时只在状态栏提示、不入列。配置里已有的重复项在加载时自动去重（保留首条），选中的 `tui_command` 归一到列表里真实存在的那条。

`settings.notify_toast` / `settings.notify_flash`：提醒方式开关（默认都 true），设置页「🔔 提醒」区两个勾选框。「运行结束」（子进程真退出，权威）与「任务完成」（屏幕静默启发式）**共用这两个开关**；两个都关就只剩页签 ✅ 图标。系统通知首次弹之前会在 HKCU 注册一次 AppUserModelID（每进程只一次），关掉通知就一个 PowerShell 都不起。

`settings.done_quiet_ms`：页签「判完成」的**延迟静默门槛**（内部毫秒存储，默认 3000）。设置页「🚦 页签状态」里以**秒**输入（可两位小数，1.00 ~ 300.00，支持 ±1 秒）。屏幕**任一可见格**静止满这个时长才判完成、才亮 ✅；在此之前一律 🔄。它是「谎报完成」与「✅ 迟亮」之间唯一的旋钮：调大 → 少谎报、✅ 更晚亮；调小 → ✅ 更快亮、但回合中途的静默（等首个 token / 跑一条不出字的命令）会被误判成完成。手改 `config.json` 的 `done_quiet_ms` 仍按毫秒，写 0 或超大值会被夹回 1000 ~ 300000。「任务完成」的系统通知另有更严的 10s 静默门槛（`TOAST_QUIET_MS`），**不随这里变**。

`settings.settings_win_pos`：设置浮层窗口左上角（窗口坐标 `[x, y]`，默认 `null`）。**`null` = 从没拖过**：每帧按「内容区右下角 − 窗口尺寸」现算，于是缩放/最大化窗口时它自动跟着走；**有值 = 用户拖过**：钉在那儿不跟窗口走（否则每次改窗口大小都会把用户摆好的位置冲掉）。两种来源最后都夹进窗口范围（至少留一条标题栏在视野里），缩小窗口/换显示器后被夹动过就顺手落盘——免得下次打开设置「什么都没弹出来」。设置页「🪟 本窗口」里的「⌂ 回到右下角」把它清回 `null`。字段是 f32，所以 `Settings` 只 derive `PartialEq`（没有 `Eq`）。

`settings.tool_paths` / `settings.tool_search_path`

**opencode 供应商配置**：设置页第三个页签，写 `~/.config/opencode/opencode.json`（有 `opencode.jsonc` 时优先那个）。只 patch `provider` 子树里本程序管理的字段（`name` / `npm` / `options.baseURL` / `options.apiKey` / `models.<id>.name`），`$schema`、顶层 `model`、`disabled_providers`、模型项的 `limit` 等一律原样保留。文件带注释（JSONC）导致解析失败时**停用编辑并报错**，绝不覆写原文件。`baseURL` 用的是 opencode 自己的键名，与 pi 页签的 `baseUrl` 不同。

字体轮廓由 vendor/fontdue-0.9.4 按需解析（首个用到的字形才 parse，~127MB 不再常驻），解析缓存只留当前物理字号一份；emoji/symbol 不进这条链，终端缺字形回落 egui 图集渲染。

渲染后端固定用 glow（OpenGL 3.3+），不再编进 wgpu：曾交给系统挑 wgpu（DX12 → Vulkan → GL），但装了 ToDesk 虚拟显示器的机器在远程会话/显示器热插拔时会设备丢失，egui-wgpu 拿不到 staging buffer 直接 panic 闪退，而 eframe 0.36 没有设备重建路径。启动时把实际 GL 版本号写进 `crash.log` 的 `[renderer]` 行，闪退复盘看它。


## 从源码构建

需要 Rust（stable，1.97+）与 C 链接器。Windows 下两种工具链任选：

- **MSVC**（推荐）：安装 [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/)（含链接器与 `rc.exe`）
- **GNU**（w64devkit）：下载 [w64devkit](https://github.com/skeeto/w64devkit/releases) 解压后把 `bin` 加入 PATH

```bash
# 本地开发构建（快、带调试信息）
cargo build

# 发布构建（体积优先：opt-level=z + LTO + strip；不用 panic=abort，保证页签崩溃可被 catch_unwind 隔离）
cargo build --release
```

产物：`target/debug/tui-project-manager.exe` 或 `target/release/tui-project-manager.exe`

> 无 `rc.exe` 时 `build.rs` 的资源编译（图标/版本信息）会警告并跳过，不影响功能。

### 版本号注入

exe 标题栏与「检查更新」用的版本号来源：`version.txt`（仓库根目录）→ `build.rs` 读取注入 `APP_VERSION` 与 Windows 资源 `FileVersion`；文件不存在则回退 `Cargo.toml` 版本。

```bash
# 例：发布前写入版本号再构建（version.txt 已 gitignore，不会被误提交）
echo "2026.01.15.0042" > version.txt
cargo build --release
rm version.txt
```

## 发布（GitHub Actions）

`.github/workflows/build-win-x64.yml` 自动完成：计算版本号 → **写入 `version.txt`** → 构建 → （可选）代码签名 → 上传产物 → 发布 pre-release tag。

- **触发**：push 到 `main`（自动版本号：日期取今天，当天已发布过才自增末尾段，跨天从 `…0001` 重新开始）；或 Actions 页面手动触发并指定版本号
- **互斥**：同一时间只允许一个构建运行，新触发自动取消在跑的旧构建
- **产物**：`tui-project-manager-win-x64-<版本号>` artifact + 同名 Release

## 故障排查

### 画面卡死（内容不动、进程还在、CPU 占用正常）

先看**可执行文件同级目录**的 `crash.log`（`main.rs` 全局 panic 钩子写的）。

本项目已发生过的两类根因：

1. **reader 线程被 VT 解析 panic 带走**（历史高频）
   症状：画面停在最后一帧，子进程还活着但不响应，进程不退出。
   原因：`parser.advance()` 解析 PTY 输出时 panic（`alacritty_terminal` 内部），
   reader 线程直接死 → PTY 再无人读 → 子进程写满管道后阻塞 →
   快照停更 → 画面永远冻结。
   现状：`session.rs` 的读循环用 `guarded()`（`catch_unwind`）包住解析，
   panic 时打日志 + 置 `exited` + break（退出会话而不是静默冻屏）；
   锁中毒一律 `into_inner()` 照旧取用（`wlock` / `rlock`）。

2. **kitty 键盘模式 push 无界堆积**（2026-10-06 实测复现）
   症状：跑 1~2 分钟后必冻屏；`crash.log` 报
   `alacritty_terminal-0.26.0/src/term/mod.rs:1296:44:
   removal index (is 0) should be < len (is 0)`。
   原因：`Term::push_keyboard_mode`（处理 `ESC [ > flags u`）栈满 4096 时
   **误对 `title_stack` 做 `remove(0)`** —— 上游把变量写错了，空栈即 panic。
   触发：应用反复重新初始化终端（实测 pi 重启 43 次/秒，每次一个 push），
   95 秒必堆到 4096。
   现状：`strip_orphan_csi_u_bytes_into(.., &mut kitty_push_budget)` 给每会话
   64 条 push 预算，超出直接丢弃（本工具本就不支持 kitty 协议，
   应答 `ESC[?u` = flags 0，栈内容不影响对端）。
   回归测试：`session::tests::kitty_push_budget_prevents_terminal_panic`
   （喂 5000 条 push 不 panic）+ `kitty_push_within_budget_is_preserved`
   （预算内不误伤）+ `kitty_push_drops_after_budget`。

复现/取证开关（排障用，默认全关）：

- `TUIPM_LOG_WRITES=1`：把写入 PTY 的每个字节打到 stderr（查杂散输入）
- `PI_TUI_WRITE_LOG=<文件>`：让 pi 自己落盘 stdout（配合上面的日志对时序）
- 复现后先核对 `crash.log` 的行号：行号变了 = 换了解析路径，别只看现象

### 终端整体失灵（无横幅、无提示符、按键/拖选/Ctrl+C·V·Tab 全无反应）

**已修（2026-10-06，两处根因，同一次事故）**

1. **reader 复用缓冲只追加不清空** —— 这才是「杂字 / 输入全废」的真正元凶。
   `strip_orphan_csi_u_bytes_into(out, ..)` 的 `out` 是 reader 每块复用的同一个
   `Vec`，但函数**从不 `clear()`**：每次 `read()` 都把「全部历史字节 + 新块」
   重新丢给 VT parser 和 `reply_to_queries`。后果是每读一块就重复应答一遍
   历史里所有 DSR/DA，子进程 stdin 收到无穷多条重复应答（实测 4 秒回显 80 KB
   垃圾），画面被吃满、输入全废。
   **规则：任何 `*_into(out, ..)` 复用的缓冲，函数入口必须 `out.clear()`。**
   回归测试：`session::tests::strip_orphan_into_overwrites_reused_buffer`
   （同一缓冲连喂两次，结果只含第二次）+ `kitty_push_drops_after_budget`
   （它的旧断言曾把「追加」写成期望值，等于给 bug 背书，改动时勿再写反）。

2. **DSR / 主 DA 被误停答** —— cmd.exe 发出 `\x1b[6n` + `\x1b[c` 后
   **ConPTY 不会替它应答**（本机实测：捆绑 conpty 1.25 与系统内置一致，
   子进程就停在初始化等应答，既不打横幅也不出提示符）。
   现在 `reply_to_queries` 应答：DSR（`\x1b[6n` / `\x1b[?6n`）、
   主 DA（`\x1b[c` → `\x1b[?62;1;2;6;9;15;22c`）、DECRQM、kitty `ESC[?u`、
   主键增强 `ESC[?2;1;0S`、XTWINOPS、OSC 10/11/4；XTVERSION 仍不答
   （没有对端消费它，泄漏为键盘输入纯是噪声）。
   回归测试：`session::tests::reply_to_queries_answers_dsr_and_da`。

> **不要再引用旧结论「ConPTY 会替子进程应答 DA/DSR，宿主一律不应答」——
> 该结论已实测证伪，害得整个终端不启动。**
> 「TUI 输入框出现 CCCC」从来不是 DSR 本身的问题，而是上面第 1 条的重复应答
> （`CCCC` ×N = N 条重复应答）。怀疑任何「ConPTY 会自动应答 X」的说法时，
> 先裸 ConPTY + cmd.exe 实测，不要靠推断。

### 终端被异常终止（子进程自己崩掉：writer_died.log / os error 232）

**已修（2026-10-06）**：不是子进程的问题，是**我们的 reader 线程被上游 panic 带走**，
子进程只是随后写管道失败被误记成“终端异常终止”。

完整链条（crash.log + writer_died.log 实况）：

```
pi/opencode 重初始化狂发 kitty push（CSI > flags u，实测 43 次/秒）
→ alacritty_terminal 0.26 上游笔误 term/mod.rs:1296：
  push_keyboard_mode 栈满 4096 时误对**空的 title_stack** 做 remove(0)
→ panic: removal index (is 0) should be < len (is 0)
→ reader 线程死 → PTY 无人读 + 快照停更（画面永久冻结、进程还活着）
→ 子进程写 stdout 管道报 os error 232 → writer_died.log
```

三处加固：

1. **kitty push 预算 64 封顶**（`KITTY_PUSH_BUDGET`，在
   `strip_orphan_csi_u_bytes_into` 里丢）：栈深恒 < 4096，panic 不可达。
   pop（`ESC[<n u`）按 n **退还预算**——单向递减会让会话活过 64 次 push 后
   kitty 协商永久失效（Enter 键行为退变）。
2. **读循环整体 `catch_unwind`**：解析以外的 panic（快照/命令/尺寸）也不再静默
   带走线程，一律收敛成「会话异常结束」+ 记日志 + 页签变可重开态。
3. **写入侧管道断 → 立即结束会话**：不再“看着活着、敲字没反应”。

回归测试：`unfiltered_kitty_push_flood_still_panics_upstream`（证明上游 bug
仍在、预算封顶是唯一防线，**别删**）、`kitty_push_budget_prevents_terminal_panic`、
`kitty_pop_refunds_push_budget`。

> ponytail：根治要 vendor 一份 alacritty 0.26 打上游笔误补丁（46MB）。
> 预算丢弃对本场景等价（只读栈顶 flags），等哪天必须保住 4096 级真实栈深再加。

### 全局异常日志

`main.rs::log_crash` 是**唯一落盘点**：`exe 同级 crash.log`（带 kind / 线程名 /
pid / 出错位置 / 回溯，4MB 滚动为 crash.log.1）。panic hook、reader 解析 panic、
writer-died 全部经它写入。

> GUI 子系统**没有控制台**（`#![windows_subsystem]`），`eprintln!` 谁也看不见——
> 排查任何异常都必须写文件，别再只打 stderr。也别往 CWD 写日志
> （旧的 `writer_died.log` 就是这么丢的）。

## 技术栈

- UI: [egui / eframe](https://github.com/emilk/egui)（OpenGL/Glow 渲染）
- 终端: [alacritty_terminal](https://github.com/alacritty/alacritty)（解析终端输出）
- 伪终端: [portable-pty](https://github.com/wez/wezterm)（winpty/conpty）
- 原生对话框: [rfd](https://github.com/Polpua/rfd)
