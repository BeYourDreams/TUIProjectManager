use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

use std::sync::atomic::Ordering;
use std::time::Instant;

use eframe::egui;
use egui::{Color32, RichText};

use crate::config::{self, ProjectSort};
use crate::session::{self, Session};
use crate::terminal;

/// 启动宽限期：会话创建后 10 秒内不弹「运行结束」/「执行完成」系统通知与
/// 任务栏闪烁。刚启动的会话 shell 初始化/命令首屏输出会制造大量看似「完成」
/// 的瞬间，宽限期过滤误报（进度型命令会在宽限期后再按正常规则提示）。
const STARTUP_GRACE_MS: u64 = 10_000;

/// 配置节流落盘间隔：仅窗口位置/尺寸变化（拖动/resize 每帧连续变化）时
/// 最多每 CONFIG_SAVE_INTERVAL 写盘一次；页签结构变化、显式保存都立即落盘。
const CONFIG_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// 全部静止时的慢心跳帧间隔（cmd/conhost 式节能：无脏区不持续重绘）。
/// 输出到达、鼠标/键盘事件都走 request_repaint() 即时唤醒，心跳只负责
/// 兜底捕获无事件干系的状态推进（任务完成通知稳定窗口、状态栏倒计时等）。
const IDLE_HEARTBEAT_MS: u64 = 500;

/// 忙时的固定帧间隔：输出/加载期间按 10 FPS 重绘。
/// ponytail: 可调帧率档（30/60）已整体移除——持续高帧率重绘干扰 Windows
/// 悬停激活窗口（焦点随鼠标）：10 FPS 正常、30 FPS 输出中实测失效（反复
/// 回归 3 次，见 921f062/0ae5904）。根治 = 锁死 10 FPS，杜绝再被调高。
const BUSY_FRAME_MS: u64 = 100;

/// 交互活跃时的帧间隔（~30 FPS）：打字回显、滚轮、拖选、按键按住是卡顿唯一
/// 能被感知的位置（输出在途时反而 100ms 足够，流式字块按 10 FPS 跳出不违和）。
/// 这是**全程序帧率上限**（页签锁 30 FPS）：其余各档都比它慢，改它就是改上限。
/// 与上面那条悬停激活矛盾不冲突：键盘/滚轮/鼠标按下这些事件本身就先把窗口
/// 激活了，悬停激活根本没在发生；而「无输入、只输出」的场景仍走 BUSY_FRAME_MS，
/// 那才是悬停会失效的窗口。
/// ponytail: 想提到 60 FPS 只把本常量改回 16（= 显示刷新率上限），不涉渲染路径。
const INTERACT_FRAME_MS: u64 = 33;

/// 本帧窗口**回到前台**（则当前页签的 ✅ 该抹掉）。
///
/// 人把窗口拉回眼前（点一下/鼠标移入悬停激活/Alt-Tab/键盘切回）就是「人在看
/// 当前页签」，✅ 该消——用户拍板：不区分用何种方式，只要窗口刚拿回焦点。
fn window_activated(ctx: &egui::Context) -> bool {
    ctx.input(|i| window_activated_events(&i.events))
}

/// [`window_activated`] 的纯函数芯（可单测）。
fn window_activated_events(events: &[egui::Event]) -> bool {
    events
        .iter()
        .any(|e| matches!(e, egui::Event::WindowFocused(true)))
}

/// 帧间隔决策：前台时 交互活跃（打字 **或** 滚动，不分档）> 输出在途 > 全静止；
/// 后台一律全静止档。纯函数，便于自检。
/// 最快档 = 33ms，即**页签帧率锁 30 FPS**；busy 里的 10 FPS 不是拍脑袋：无输入
/// 的持续高帧率重绘实测干扰 Windows 悬停激活窗口（30 FPS 失效、10 正常，见
/// 921f062/0ae5904），所以帧率只对「窗口已被激活」的时刻放开。要更高输出
/// 帧率先根治那个干扰源，再动 BUSY_FRAME_MS。
fn frame_delay_ms(interacting: bool, busy: bool, app_fg: bool) -> u64 {
    // 窗口不在前台 → 一律慢心跳，画面没人看。高帧率重绘在这里只有两笔账：
    // 白烧 CPU；干扰 Windows「鼠标移入激活窗口」——这项功能只在**未激活**
    // 窗口上发生，重叠的恰好就是这一档。回前台第一帧即恢复原档，人一坐下
    // 就是正常帧率，感知不到降档。
    if !app_fg {
        IDLE_HEARTBEAT_MS
    } else if interacting {
        INTERACT_FRAME_MS
    } else if busy {
        BUSY_FRAME_MS
    } else {
        IDLE_HEARTBEAT_MS
    }
}

/// 页签状态判定：只看**屏幕可见格的变化**（reader 逐块比对快照）。最近
/// [`DONE_QUIET_MS`] 内屏幕**任何一个格**变过（含单格动画/进度）→ 🔄，
/// 静够时长 → ✅。整屏重画同样的字（转义重绘）与 resize 凑出的 diff 不算变化。
///
/// 「任何一个格」：网络请求等单格 spinner/进度动画会刷新活动时间戳，保持 🔄；
/// 代价是 1Hz 时钟/秒表这类持续小刷新也会常驻 🔄（与慢进度在屏幕上不可区分）。
/// 另一侧代价：真·无任何画面变化的静默等待会在门槛后被判为完成。
///
/// 为什么默认 3s 而不是更短（用户反馈「状态被误判完成，实际还在执行中」）：
/// agent 回合里的静默极常见——按下回车到首个 token 到达（模型排队/网络）、跑一条
/// 不出字的命令（编译、等网络）、工具执行期间 TUI 只在有变化时重绘。这些静默与
/// 「回合真的跑完了」在屏幕上**不可区分**，所以只能整体后延：✅ 推迟 3s 亮起，
/// 换来这 3s 内继续亮 🔄。代价是真跑完的页签晚 3s 变 ✅（页签在跑态多挂 3s，
/// 远好过谎报完成 + 误弹「任务完成」）。系统通知另有更严的 [`TOAST_QUIET_MS`]
/// （10s），不受此值影响。
///
/// **已开放成设置**（`settings.done_quiet_ms`，设置页「🚦 页签状态」里填）：
/// 3s 只是默认值。它本质是「谎报完成」与「✅ 迟亮」之间的取舍，没有两头都好的
/// 数——手上 agent 的静默节奏各机器不一样，所以交给用户调。本常量退化为默认值
/// 与单测口径（判定函数一律按参数走，不读全局）。合法区间见 config.rs 的
/// [`config::DONE_QUIET_MIN_MS`] / [`config::DONE_QUIET_MAX_MS`]。
/// 生产路径已全走 `settings.done_quiet_ms`，只剩单测拿它当固定口径，故在非
/// test 构建下放行死代码告警（与 `cmd_arg` 同理）。
#[cfg_attr(not(test), allow(dead_code))]
const DONE_QUIET_MS: u64 = 3_000;

/// `last_scroll_ms`（terminal.rs 统一记账），**只用来把整窗帧率拉到交互档**
/// （见 [`frame_delay_ms`]）。页签状态判定不读这两个时间戳：回显与真输出同路。
const INPUT_ACTIVE_MS: u64 = 1_500;
/// 滚轮帧率窗口（比键盘短）：滚轮转发后 TUI 整屏重绘，回显只追这几帧的跟手。
/// 本地缓冲滚动（普通 shell）不产生 PTY 输出，不写此字段。
const SCROLL_ECHO_MS: u64 = 500;
/// 「执行完成」通知/闪烁需在 ✅ 稳定停留 2s（过滤 🔄↔✅ 间隙横跳）。
const DONE_STABLE_MS: u64 = 2_000;
/// 「运行/完成」状态的重算间隔：**最快 1 秒一次**（用户拍板的降频）。
///
/// 页签图标与「任务完成」通知都读同一份每秒快照（Session.state_icon /
/// state_done），好处三条：① 检测频率封顶（帧率再高也不重算时间判据）；
/// ② 图标不会亚秒抖动；③ 图标与通知不会各判各的、互相打脸。
/// 三个**事件驱动**的例外不排队，立即重算：首次判定、退出/加载态翻转（❌ 与
/// 启动 🔄 必须即时）、屏幕刚出现过新变化（命令刚跑起来 🔄 要立刻亮）。
const STATE_CHECK_MS: u64 = 1_000;
/// 同一页签两条系统通知的最小间隔：完成提醒每轮 ✅ 都可再弹（done_notified
/// 随 ✅ 离开复位），靠 10s 节流防周期输出/退出-完成连发轰炸（用户拍板）。
const TOAST_MIN_INTERVAL_MS: u64 = 10_000;
/// 「任务完成」系统通知的**静默门槛**，比页签图标的 [`DONE_QUIET_MS`] 更严。
///
/// 为什么要分开：图标与系统通知的代价不对等。图标错了刷新一眼就过去了，而
/// 通知是**打断式**的（弹系统toast + 任务栏闪烁），误报一次就是「任务没干完就报
/// 完成」的信任崩塌。纯输出启发式在 agent 回合**中途**的静默极常见：
///   · 按下回车到首个 token 到达（模型排队 + TTS）常 >3s；
///   · 跑一条几秒到几十秒不出字的命令（编译 / 等待网络 / sleep）；
///   · 工具执行期间 TUI 只在有变化时重绘，动画通道本来就是一阵一阵的。
/// 这些静默在信息上与「回合真跑完了」**不可区分**（屏幕启发式的固有边界，同
/// 这些静默在屏幕上与「回合真跑完了」不可区分），所以通知侧只能靠更长静默换误报率：
/// 静默 ≥10s + ✅ 稳定 2s 才报，即真实回合结束后约 12s 提醒一次。
/// 宁可迟报不可误报——就这一个数可调（用户反馈“老是错误弹任务完成”）。
const TOAST_QUIET_MS: u64 = 10_000;
/// 后台页签收割子进程（try_wait）的低频间隔：孙进程继承 ConPTY 句柄时管道
/// 不 EOF，reader 判不了退出，只能低频轮询进程状态（每帧 syscall 不值得）。
const BG_REAP_MS: u64 = 3_000;

/// 通知过滤阈值：会话累计实质输出字节数（非动画块的可打印字节，见
/// session.rs out_bytes）不足此值时，「运行结束」/「任务完成」一律不弹通知。
/// 过滤目标：终端零输入零输出、界面无任何变化却突然弹「完成」的误报——
/// bare shell 提示符（一二十字节）、秒退命令、纯 spinner 动画（动画不计入
/// 可打印字节）都不构成用户可看的内容；任何一行真实命令输出（>32 字节）
/// 即达标，正常任务完成提醒不受影响。
const MIN_OUTPUT_BYTES: u64 = 32;

/// 首页里的两个子页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Main,
}

/// 顶部页签：第一个永远是首页，后面每个对应一个终端会话。
///
/// 设置**不是**页签（原先是常驻的 `⚙ 设置` 页签，已删）：它改成右下角一颗
/// 「⚙ 设置」按钮 + 一个可关闭、可拖动的浮层窗口，见 `settings_button` /
/// `settings_window`。理由：设置是低频动作，不值得常驻页签栏、也不该被
/// Ctrl+Tab / 拖拽重排 / 页签滚动一起卷进来。
pub enum Tab {
    Home,
    // Session 承载大量缓存（galley/图集/hash 缓冲）约 26KB，
    // 不 Box 会让每个 Tab 都撑到最大变体大小。
    Session(Box<Session>),
    /// 重启/切换命令期间的占位页签：保持位置不变，标题可见，
    /// 防止页签消失再出现的闪烁。
    Placeholder { title: String },
}

/// 待下一帧在会话页签布局里重新启动/切换命令的会话（异步，不阻塞 UI）。
pub struct PendingRelaunch {
    pub tab_index: usize,
    pub title: String,
    pub dir: String,
    pub cmd: String,
}



/// 待下一帧在会话页签布局里启动的会话。
/// 点击「启动」时若立刻 spawn，窗口还停在首页布局，拿不到终端真实可用面积，
/// 只能估算（窗口减左栏/状态栏余量），与会话页签全宽实际面积恒差一截；TUI
/// 启动即按估算尺寸整屏画页，首帧 resize 事件偶发丢失 → 页面尺寸对不上窗口。
/// 推迟一帧：下一帧的中央面板布局已切到会话页签，按精确尺寸 spawn，零纠正。
pub struct PendingLaunch {
    pub title: String,
    pub dir: String,
    pub cmd: String,
}

/// 输入弹窗的类型与当前文本。
pub enum InputDialog {
    AddProject { name: String, path: String },
    Rename { value: String },
    EditPath { value: String },
}

impl InputDialog {
    fn title(&self) -> &'static str {
        match self {
            InputDialog::AddProject { .. } => "添加项目",
            InputDialog::Rename { .. } => "重命名项目",
            InputDialog::EditPath { .. } => "修改项目路径",
        }
    }
}

/// 页签操作（关闭/重启/切换命令）统一走这个确认。
#[derive(Clone)]
pub enum TabOp {
    CloseOne,
    CloseMany(CloseScope),
    Restart,
    SwitchCommand(String),
}

/// 确认弹窗。
pub enum ConfirmDialog {
    DeleteProject { index: usize, name: String },
    /// 会话页签崩溃后的处理选择：重新打开 / 关闭。
    RelaunchSession { dir: String, title: String, reason: String },
    /// 页签操作二次确认：x/双击/关闭菜单/重启/切换命令共用。
    TabOperation {
        op: TabOp,
        /// 单目标页签索引（CloseMany 时为点击的那个页签）。
        index: usize,
        title: String,
        dir: String,
        /// 目标中是否有仍在运行的会话（用于提示文案）。
        running: bool,
        /// CloseMany 时命中的会话数。
        count: usize,
    },
    /// 关闭软件时仍有运行中的会话，需二次确认。
    CloseApp { running: usize },
    /// 自更新装好后点「重启应用」：与关软件同款占用提醒，确认后 spawn 新进程退出。
    RestartApp { running: usize },
}

/// 页签栏点击/右键菜单产生的动作。
enum TabAction {
    Activate(usize),
    Close(usize),
    CloseAll,
    CloseLeft(usize),
    CloseRight(usize),
    OpenDir(usize),
    OpenVSCode(usize),
    Duplicate(usize),
    SwitchCommand(usize, String),
    Restart(usize),
}

/// 右键页签的批量关闭范围。左/右都以右键点中的那个页签为界；首页恒在 0，永不参与。
#[derive(Clone, Copy)]
pub enum CloseScope {
    All,
    Left,
    Right,
}

/// 项目列表点击/双击/右键菜单产生的动作。
enum ProjectAction {
    Select(usize),
    Launch(usize),
    OpenDir(usize),
    OpenVSCode(usize),
    Rename(usize),
    EditPath(usize),
    Delete(usize),
    ToggleHide(usize),
}

/// 加载中文字体作为 Proportional 与 Monospace 的 fallback。
/// 基础字体用内嵌 HACK（替代 egui 默认 Ubuntu+NotoEmoji，省 ~15MB，UI 无 emoji
/// 需求）；CJK 优先 simhei.ttf（~9MB 单 face，比 msyh.ttc 20MB 省 11MB 且解析快，
/// 终端渲染效果稍逊雅黑）。
fn setup_fonts(ctx: &egui::Context) {
    // 基础等宽字体：UI 菜单/按钮/列表与终端共用，中文回落到 cjk。
    ctx.add_font(egui::epaint::text::FontInsert::new(
        "hack",
        egui::epaint::text::FontData::from_static(epaint_default_fonts::HACK_REGULAR),
        vec![
            egui::epaint::text::InsertFontFamily {
                family: egui::FontFamily::Proportional,
                priority: egui::epaint::text::FontPriority::Lowest,
            },
            egui::epaint::text::InsertFontFamily {
                family: egui::FontFamily::Monospace,
                priority: egui::epaint::text::FontPriority::Lowest,
            },
        ],
    ));
    let candidates = [
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\msyhbd.ttc",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(data) = std::fs::read(path) {
            ctx.add_font(egui::epaint::text::FontInsert::new(
                "cjk",
                egui::epaint::text::FontData::from_owned(data),
                vec![
                    egui::epaint::text::InsertFontFamily {
                        family: egui::FontFamily::Proportional,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                    egui::epaint::text::InsertFontFamily {
                        family: egui::FontFamily::Monospace,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                ],
            ));
            break;
        }
    }
    // 状态图标 ✅🔄❌ 是 emoji，HACK/CJK 无这些字形 → 显示方块。注入系统
    // Segoe UI Emoji 作逐字形兜底（egui 按缺字形回退，不影响 ASCII/CJK 度量）；
    // seguisym.ttf 额外覆盖 ✓✗ 等符号。仅缺失时入图集，内存开销≈0。
    let emoji = [
        ("segoe-emoji", r"C:\Windows\Fonts\seguiemj.ttf"),
        ("segoe-symbol", r"C:\Windows\Fonts\seguisym.ttf"),
    ];
    for (name, path) in emoji {
        if let Ok(data) = std::fs::read(path) {
            ctx.add_font(egui::epaint::text::FontInsert::new(
                name,
                egui::epaint::text::FontData::from_owned(data),
                vec![
                    egui::epaint::text::InsertFontFamily {
                        family: egui::FontFamily::Proportional,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                    egui::epaint::text::InsertFontFamily {
                        family: egui::FontFamily::Monospace,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                ],
            ));
        }
    }
}

/// 应用深浅主题（egui 全部控件/字体颜色随之切换）。
fn apply_theme(ctx: &egui::Context, dark: bool) {
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
    // 全局文本纯色：深色模式一律纯白、浅色模式一律纯黑，覆盖列表/按钮/状态栏等
    // 所有控件自带的灰色系配色（显式 RichText 强调色仍保留）。
    // 选中底色统一淡灰、选中文字近黑：深浅主题一致，汉字笔划在淡灰底上最稳。
    ctx.all_styles_mut(|style| {
        style.visuals.override_text_color = Some(if dark {
            Color32::WHITE
        } else {
            Color32::BLACK
        });
        style.visuals.selection.bg_fill = Color32::from_gray(176);
        style.visuals.selection.stroke.color = Color32::from_gray(24);
    });
}

/// 从 eframe 的创建上下文里取原生窗口句柄（Windows HWND）。
fn hwnd_of(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    match cc.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get(),
        _ => 0,
    }
}

// 固定深色标题栏：egui 的 ThemePreference 只改面板颜色，标题栏由 DWM 绘制，
// 需要显式 DwmSetWindowAttribute。固定为黑色标题栏，不随深浅主题切换。
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: isize,
        attr: u32,
        attr_value: *const std::ffi::c_void,
        attr_size: u32,
    ) -> i32;
}

#[link(name = "uxtheme")]
unsafe extern "system" {
    fn SetWindowTheme(hwnd: isize, psz_sub_app_name: *const u16, psz_sub_id_list: *const u16) -> i32;
}

#[cfg(windows)]
#[repr(C)]
struct WinPoint { x: i32, y: i32 }

#[cfg(windows)]
unsafe extern "system" {
    fn GetCursorPos(lppoint: *mut WinPoint) -> i32;
    fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
}

/// 鼠标是否在原生标题栏上（WM_NCHITTEST → HTCAPTION）。
/// 标题栏由系统绘制、不在 egui 的 screen_rect 里：指针一移上去 egui 就收到
/// PointerGone，`rect_contains_pointer` 判不到；但 winit 仍会转发 WM_MOUSEWHEEL，
/// 所以在这里补一次命中测试。窗口控件（最小化/关闭等）不算标题栏。
fn cursor_over_titlebar(hwnd: isize) -> bool {
    #[cfg(windows)]
    {
        if hwnd == 0 {
            return false;
        }
        let mut p = WinPoint { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return false;
        }
        const WM_NCHITTEST: u32 = 0x0084;
        const HTCAPTION: isize = 2;
        // MAKELONG(x, y)：两个 16 位有符号坐标打包进 lParam。
        let lparam = (((p.y as i32) << 16) | (p.x & 0xffff)) as isize;
        unsafe { SendMessageW(hwnd, WM_NCHITTEST, 0, lparam) == HTCAPTION }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        false
    }
}

/// 只设 DWM 深色属性，不调 refresh_titlebar（避免 SWP_FRAMECHANGED 重置 hover 跟踪）。
/// 再调 SetWindowTheme 把主题名钉回 DarkMode_Explorer：winit 深浅切换只会
/// SetWindowTheme(hwnd, L"", …) 复位主题名，纯 DwmSetWindowAttribute 压不住它；
/// Win11 额外把标题栏底色钉成纯黑、文字纯白（Win10 不支持这两个属性，静默失败）。
#[cfg(target_os = "windows")]
fn set_dwm_dark(hwnd: isize) {
    if hwnd == 0 { return; }
    let value: i32 = 1;
    unsafe {
        for attr in [20u32, 19u32] {
            let ok = DwmSetWindowAttribute(
                hwnd,
                attr,
                &value as *const i32 as *const std::ffi::c_void,
                4,
            );
            if ok >= 0 { break; }
        }
    }
    unsafe {
        // Win11：标题栏底色纯黑、文字纯白（属性 35/36；Win10 不支持，返回失败忽略）。
        let black: u32 = 0x0000_0000;
        let white: u32 = 0x00FF_FFFF;
        DwmSetWindowAttribute(hwnd, 35, &black as *const u32 as *const std::ffi::c_void, 4);
        DwmSetWindowAttribute(hwnd, 36, &white as *const u32 as *const std::ffi::c_void, 4);
        // 主题名钉回深色：winit 的 SetTheme(Light) 只 SetWindowTheme(hwnd, L"", …)。
        let dark_name = "DarkMode_Explorer\0".encode_utf16().collect::<Vec<u16>>();
        SetWindowTheme(hwnd, dark_name.as_ptr(), std::ptr::null());
    }
}

/// 设 DWM 深色 + 强制重绘标题栏（SWP_FRAMECHANGED）。仅初始化时调一次。
#[cfg(target_os = "windows")]
fn set_titlebar_theme(hwnd: isize) {
    if hwnd == 0 { return; }
    set_dwm_dark(hwnd);
    unsafe { refresh_titlebar(hwnd); }
}

/// 强制重绘标题栏非客户区：SWP_FRAMECHANGED 让 DWM 重新布局非客户区
/// （触发 WM_NCCALCSIZE），RedrawWindow 立即重绘帧。
/// 注意：每次调用会重置 winit 的 hover 跟踪，导致「鼠标悬停激活窗口」失效，
/// 因此只在初始化时调用，不在每帧轮询中调用。
#[cfg(target_os = "windows")]
unsafe fn refresh_titlebar(hwnd: isize) {
    unsafe extern "system" {
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            uflags: u32,
        ) -> i32;
        fn RedrawWindow(
            hwnd: isize,
            lprc_update: *const std::ffi::c_void,
            hrgn_update: isize,
            uflags: u32,
        ) -> i32;
    }
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const RDW_FRAME: u32 = 0x0400;
    const RDW_INVALIDATE: u32 = 0x0001;
    const RDW_UPDATENOW: u32 = 0x0100;
    unsafe {
        SetWindowPos(
            hwnd,
            0,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        RedrawWindow(hwnd, std::ptr::null(), 0, RDW_FRAME | RDW_INVALIDATE | RDW_UPDATENOW);
    }
}

/// 深浅主题下可读的提示色。
fn ui_warn(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(220, 170, 60)
    } else {
        Color32::from_rgb(160, 125, 15)
    }
}

/// 查询 Windows 注册表获取系统 AppsUseLightTheme 值：
/// 0 = 深色，1 = 浅色。egui 的 system_theme() 依赖 WM_SETTINGCHANGE 消息，
/// 窗口未激活/消息丢失时返回 None，导致跟随系统主题检测失效。
/// 直接读注册表更可靠。
#[cfg(target_os = "windows")]
fn query_windows_dark_mode() -> bool {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            lp_subkey: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }
    const HKEY_CURRENT_USER: isize = 0x80000001;
    const KEY_READ: u32 = 0x20019;
    // Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme
    let key_path: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: isize = 0;
    let hr = unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, key_path.as_ptr(), 0, KEY_READ, &mut hkey)
    };
    if hr != 0 {
        return true; // 打不开默认深色
    }
    let mut data_type: u32 = 0;
    let mut data: u32 = 0;
    let mut data_size: u32 = 4;
    let hr = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &mut data_type,
            &mut data as *mut u32 as *mut u8,
            &mut data_size,
        )
    };
    unsafe { RegCloseKey(hkey); }
    if hr != 0 {
        return true; // 读取失败默认深色
    }
    data == 0 // AppsUseLightTheme=0 → 深色
}

fn ui_ok(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(90, 200, 90)
    } else {
        Color32::from_rgb(35, 150, 45)
    }
}


/// 对比不足（含真假同色）时翻成黑/白兑底，保证文字与背景永不相同。
fn forced_contrast_color(fg: Color32, bg: Color32) -> Color32 {
    let lum = |c: Color32| 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
    if (lum(fg) - lum(bg)).abs() < 60.0 {
        if lum(bg) > 128.0 {
            Color32::BLACK
        } else {
            Color32::WHITE
        }
    } else {
        fg
    }
}

/// 网络诊断日志：保留调用点但不再落盘（用户要求移除写入 update.log 的逻辑，
/// 除错信息不对外写文件；误用时改回带时间戳追加即可）。
#[allow(unused_variables)]
fn log_update(_msg: &str) {}

const PROXY_ENV_KEYS: &[&str] = &[
    "http_proxy", "https_proxy", "all_proxy", "ftp_proxy", "no_proxy", "HTTP_PROXY",
    "HTTPS_PROXY", "ALL_PROXY", "FTP_PROXY", "NO_PROXY",
];

/// 单次网络通道选择。Auto = 每次重新探测本机可用代理；Direct = 强制直连；
/// Proxy = 强制走指定代理。用 thread_local 是为了让一次自更新尝试里的所有
/// curl 子进程（探查资产 → API 兜底 → 下载分片）共享同一通道，不必把参数
/// 穿过 probe_first / download_chain 的整条调用链。
#[derive(Clone, Debug)]
enum NetOverride {
    Auto,
    Direct,
    Proxy(String),
}

thread_local! {
    static NET_OVERRIDE: std::cell::RefCell<NetOverride> =
        std::cell::RefCell::new(NetOverride::Auto);
    static PREFER_MIRROR: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

fn set_net_override(mode: NetOverride) {
    NET_OVERRIDE.with(|o| *o.borrow_mut() = mode);
}

fn set_prefer_mirror(v: bool) {
    PREFER_MIRROR.with(|p| p.set(v));
}

fn prefer_mirror() -> bool {
    PREFER_MIRROR.with(|p| p.get())
}

fn normalize_proxy_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // 注册表 ProxyServer 既可能是 host:port，也可能是
    // "http=host:port;https=host:port"。
    let pick = if s.contains('=') {
        s.split(';')
            .find_map(|part| {
                let (k, v) = part.split_once('=')?;
                let k = k.trim().to_ascii_lowercase();
                (k == "https" || k == "http").then(|| v.trim().to_string())
            })
            .or_else(|| {
                s.split(';').next().and_then(|p| p.split_once('=').map(|(_, v)| v.trim().to_string()))
            })
    } else {
        Some(s.to_string())
    }?;
    let pick = pick.trim();
    if pick.is_empty() {
        return None;
    }
    let url = if pick.contains("://") {
        pick.to_string()
    } else {
        format!("http://{pick}")
    };
    Some(url)
}

fn default_proxy_port(scheme: &str) -> u16 {
    match scheme.to_ascii_lowercase().as_str() {
        "https" => 443,
        "socks5" | "socks5h" | "socks4" | "socks4a" => 1080,
        _ => 80,
    }
}

/// 探活代理端口。死掉的本地代理（Clash/Steam++ 关了但环境变量还在）必须
/// 立刻回退直连，否则 curl 会在每个源上白等连接超时，5 次重试全废。
fn proxy_port_open(url: &str) -> bool {
    use std::net::ToSocketAddrs;
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let rest = rest.split('@').last().unwrap_or(rest); // 去掉 user:pass@
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() {
        return false;
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let Some(end) = inner.find(']') else { return false };
        let host = &inner[..end];
        let port = inner[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or_else(|| default_proxy_port(scheme));
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p.parse::<u16>().unwrap_or(0))
    } else {
        (authority, default_proxy_port(scheme))
    };
    if host.is_empty() || port == 0 {
        return false;
    }
    let Ok(mut addrs) = (host, port).to_socket_addrs() else { return false };
    addrs.any(|addr| std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(300)).is_ok())
}

/// 每次调用都重新探测，不使用 OnceLock：用户可能在两次重试之间打开/关闭
/// 加速器，缓存住第一次的结果正是「5 次重试全打同一条死路」的根因之一。
fn detect_proxy_url() -> Option<String> {
    for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(v) = std::env::var(k) {
            if let Some(u) = normalize_proxy_url(&v) {
                if proxy_port_open(&u) {
                    return Some(u);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("reg");
        cmd.args(["query", r"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"]);
        cmd.creation_flags(0x08000000);
        if let Ok(out) = cmd.output() {
            let s = String::from_utf8_lossy(&out.stdout);
            let enabled = s.lines().any(|l| l.contains("ProxyEnable") && l.trim_end().ends_with("0x1"));
            if enabled {
                if let Some(line) = s.lines().find(|l| l.contains("ProxyServer")) {
                    let val = line.split_whitespace().last().unwrap_or("");
                    if let Some(u) = normalize_proxy_url(val) {
                        if proxy_port_open(&u) {
                            return Some(u);
                        }
                    }
                }
            }
        }
    }
    None
}

fn active_proxy_url() -> Option<String> {
    NET_OVERRIDE.with(|o| match &*o.borrow() {
        NetOverride::Direct => None,
        NetOverride::Proxy(u) => Some(u.clone()),
        NetOverride::Auto => detect_proxy_url(),
    })
}

fn net_mode_label_from(mode: &NetOverride) -> String {
    match mode {
        NetOverride::Direct => "直连".to_string(),
        NetOverride::Proxy(u) => format!("代理 {u}"),
        NetOverride::Auto => match detect_proxy_url() {
            Some(u) => format!("自动（代理 {u}）"),
            None => "自动（直连）".to_string(),
        },
    }
}

fn clear_proxy_env(cmd: &mut std::process::Command) {
    for k in PROXY_ENV_KEYS {
        cmd.env_remove(k);
    }
}


/// 与 `apply_net()` 的分支保持一致：Direct → None，Proxy → Some，Auto → 现场探活。
fn current_proxy() -> Option<String> {
    active_proxy_url()
}

/// 用进程内 HTTP 客户端请求 URL 并把响应体取回内存（自更新与工具资产表探查共用）。
/// 网络通道由 `current_proxy()` 按当前 NetOverride（自动/直连/强制代理）决定。
fn curl_get(url: &str, connect_timeout: u64, max_time: u64) -> Result<Vec<u8>, String> {
    let proxy = current_proxy();
    let (body, _) = crate::net::get_bytes(url, proxy.as_deref(), connect_timeout, max_time)?;
    Ok(body)
}

/// GitHub HTML 302：用进程内 HEAD 跟随重定向，返回最终 URL，
/// 从里面挖 /releases/tag/<tag> 的活儿交给 parse_tag。
/// 网络通道由 `current_proxy()` 按当前 NetOverride 决定。
fn fetch_tag_html(url: &str, connect_timeout: u64, max_time: u64) -> Result<String, String> {
    let proxy = current_proxy();
    crate::net::redirect_url(url, proxy.as_deref(), connect_timeout, max_time)
}

/// 跑一段 PowerShell 并把 stdout 取回（redirect 时 PS 输出编码默认 GBK，ASCII
/// 无差异，仍显式钉死 UTF-8 防意外）。CreationFlags CREATE_NO_WINDOW 不闪黑
/// 窗，与 curl 路径一致。
#[cfg(windows)]
fn ps_run(script: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("powershell");
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    // PowerShell/WinHTTP 自己吃系统代理；只在本次明确强制直连时清掉残留
    // env 代理，避免死代理端口卡住。
    if active_proxy_url().is_none() {
        clear_proxy_env(&mut cmd);
    }
    let out = cmd
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(script)
        .output()
        .map_err(|e| format!("启动 PowerShell 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!("PowerShell 退出码 {}", out.status.code().unwrap_or(0)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

const SELF_REPO: &str = "BeYourDreams/TUIProjectManager";

/// 本软件自身 Release 的页面前缀（资产片段 / 标签页 URL 拼在这里）。
const SELF_REPO_PAGE: &str = "https://github.com/BeYourDreams/TUIProjectManager";

/// 探查源的**正文形态**：既决定「怎么把正文取回来」，也决定「正文里挖什么」。
///
/// 这套枚举 + 下面的 Probe/probe_first 就是「检查更新」的镜像源下载逻辑本身，
/// pi / opencode 的资产表探查直接复用它（同一份 GH_MIRRORS、同一份 curl 直连、
/// 同一套「逐个尝试」调度），不再各写一串只直连 api.github.com 的取数逻辑。
#[derive(Clone, Copy)]
enum ProbeKind {
    /// JSON 响应体：解析后由 extract 取字段（GitHub API 取 tag_name）。
    Json(fn(&serde_json::Value) -> Option<String>),
    /// GitHub HTML 302：curl -L 后只取重定向头（`-w %{redirect_url}`），不下载
    /// 正文，免 API 限流。
    HtmlTag,
    /// HTML 正文原样取回（expanded_assets 资产列表片段）。
    Html,
    /// JSON **数组**响应体（GitHub `/releases` 发布列表，取回正文后由 parse
    /// 逐个 release 读 tag + assets）。取数通道与 Json 完全相同，区别只在于
    /// 顶层是数组而不是对象——单列一档是为了让调用点的语义自洽（配 Json 会
    /// 让人以为能直接取 `tag_name`）。
    JsonList,
}

/// 一个探查源。desc/URL/通道/超时档位都在这里配，probe_first 负责逐个调度。
/// repo/tag 挂在源上（parse 是 fn 指针、捕获不了局部变量，由解析方自行取用）。
struct Probe {
    desc: String,
    url: String,
    kind: ProbeKind,
    /// 属 GH_MIRRORS 加速池（挂了零成本的一档）：串行下可按 PROBE_POOL_BUDGET
    /// 提前跳过剩下的池内源，curl 直连保底则永远试到底。
    pool: bool,
    /// 连接超时 / 总超时（秒）。
    ct: u64,
    mt: u64,
    /// 本次探查的仓库与标签（解析正文时按需取用；tag 探查不关心）。
    repo: String,
    tag: String,
}

impl Probe {
    fn new(desc: &str, url: String, kind: ProbeKind, ct: u64, mt: u64) -> Self {
        Self {
            desc: desc.to_string(),
            url,
            kind,
            pool: false,
            ct,
            mt,
            repo: String::new(),
            tag: String::new(),
        }
    }

    /// 标为「加速池」源：逐个尝试时可以按预算提前跳过（见 probe_first）。
    fn pool(mut self) -> Self {
        self.pool = true;
        self
    }

    /// 标上本次探查的 repo / tag，供 parse 从正文里定位资产。
    fn ctx(mut self, repo: &str, tag: &str) -> Self {
        self.repo = repo.to_string();
        self.tag = tag.to_string();
        self
    }
}

/// 按 kind 取回单个源的正文（已归一：JSON/HTML 给原文，HtmlTag 给重定向 URL）。
/// 具体「从正文里取值」交给 probe_first 的 parse（fn 指针，取数与解析分层）。
fn probe_body(p: &Probe) -> Result<String, String> {
    match p.kind {
        ProbeKind::HtmlTag => fetch_tag_html(&p.url, p.ct, p.mt),
        ProbeKind::Json(_) | ProbeKind::Html | ProbeKind::JsonList => {
            let b = curl_get(&p.url, p.ct, p.mt)?;
            Ok(String::from_utf8_lossy(&b).into_owned())
        }
    }
}

/// 拉取某个 repo 的最新 tag 的源表：GH_MIRRORS 国内镜像（每个前缀拼在
/// api.github.com 直链前）、GitHub HTML 302（免 API 限流）、GitHub API
/// （可能限流）。
/// **这里曾经有一个 jsDelivr 源（`data.jsdelivr.com/v1/packages/gh/{repo}`），
/// 已删除——它答的根本不是同一个问题。** 该接口返回的是该仓库**发布到 npm 的
/// 包版本**，与 GitHub Release 的 tag 是两套编号，混用会直接把下载链打死：
///  - opencode：npm 包（`opencode-ai`）最新版是 `2.0.20`，而 Release tag 是
///    `v1.18.33`。`2.0.20` 这个 tag 根本不存在，拼出的直链
///    `.../releases/download/2.0.20/opencode-windows-x64.zip` 必然 404；
///  - pi：npm 版本 `0.99.1` 被剥掉了 `v` 前缀，真实 tag 是 `v0.99.1`，
///    直链同样 404。
/// 附带伤害：错 tag 还会喂给 `version_newer`（`2.0.20 > 1.18.32`），于是装完
/// 也永远显示「有新版本」，下载按钮反复冒出来。
/// jsDelivr 还是个抢跑很快的 CDN，一旦被排在前面就**总是它先赢**，其他源根本没机会纠正。
///
/// 现在这里只放「以 GitHub Release 为准」的源；万一将来又混进答非所问的源，
/// `download_tool_archive` 还会用发布列表兜底（见 pick_release_tag_with_assets），
/// 错 tag 会被就地纠正成「真正带产物的那个 tag」，而不是 5 次重试白烧 300MB。
///
/// 镜像一律 `.pool()` 标记：逐个尝试时它们是「快赢的一档」，预算用尽就跳过
/// 剩下的，把时间留给 curl 直连保底（见 probe_first）。
fn tag_probes(repo: &str) -> Vec<Probe> {
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let html_url = format!("https://github.com/{repo}/releases/latest");

    let gh_api: fn(&serde_json::Value) -> Option<String> =
        |v| v["tag_name"].as_str().map(str::to_string);
    let mut sources: Vec<Probe> = Vec::new();
    for m in GH_MIRRORS {
        sources.push(
            Probe::new(m, format!("{m}{api_url}"), ProbeKind::Json(gh_api), 3, 6).pool(),
        );
    }
    sources.push(Probe::new("GitHub HTML", html_url.clone(), ProbeKind::HtmlTag, 6, 12));
    sources.push(Probe::new("GitHub API", api_url.clone(), ProbeKind::Json(gh_api), 6, 12));
    #[cfg(not(windows))]
    let _ = (api_url, html_url);
    sources
}

/// tag 是否长得像 GitHub Release 的 tag：首字符是字母/数字，其余只允许
/// 字母数字与 `.` `-` `_` `+`，长度 ≤ 64（`v1.18.33` / `1.0.0-rc.1` 都过）。
///
/// 这是 tag 解析的**最后一道闸**：解析器一旦咬到 HTML 模板、错误页或某个
/// 答非所问的源，凭形状就能拒掉，不必把垃圾 tag 放行进下载链。
fn is_plausible_tag(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars().all(|c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

/// 从 HTML 里挖 tag。两种形态都含 `/releases/tag/<tag>`：
///  - curl 的 HtmlTag 源给的是**重定向 URL**（整段就是那一个链接）；
///  - PS 的 HtmlTag 源给的是**标签页整页正文**。
///
/// **旧实现只取正文里第一个 `/releases/tag/`，在标签页正文上必然咬错。**
/// GitHub 是 React 页，`<head>` 里有一行路由元数据
/// `<meta name="route-pattern" content="/:user_id/:repository/releases/tag/*name">`
/// ——它排在真正的 tag 链接**前面**，于是 `find` 命中它，抠出来的「tag」是
/// `/*name" data-turbo-transient>` 这种 HTML 碎片。它照样非空、能过
/// 「返回空 tag」检查、照样赢下探查（curl 直连 8s 连通时，镜像往往还没回来），
/// 于是状态栏顶上冒出一个鬼版本号，点下去拼出的
/// `…/releases/download/*name" data-turbo-transient>/opencode-windows-x64.zip`
/// 必然 404——**正是「检测出一个乱七八糟的版本、点下载却全挂」这类事故的形状**。
///
/// 改成：按出现顺序扫全部 `/releases/tag/`，逐个取到分隔符为止的片段，用
/// `is_plausible_tag` 过滤，第一个**合法**的即答案（真实 tag 紧随其后）；
/// 一个都没有就判失败，让这一源安静退场（别的源还在跑）。标签页正文里
/// 13 处 `/releases/tag/` 依次是 `*name`（模板）、`v1.18.33`×6（真 tag）、
/// `v1.18.33&quot;,...`（内嵌 JSON，被 `;` 截断后仍不合法）——只有第 2 类
/// 能过闸。
fn parse_tag_from_html(body: &str) -> Result<String, String> {
    const NEEDLE: &str = "/releases/tag/";
    let stop = |c: char| {
        c == '\'' || c == '"' || c == '<' || c == '>' || c == '?' || c == '#' || c == '/'
            || c == '\\' || c.is_whitespace() || c == ';'
    };
    let mut from = 0usize;
    while let Some(rel) = body[from..].find(NEEDLE) {
        let at = from + rel;
        let start = at + NEEDLE.len();
        let end = body[start..]
            .find(stop)
            .map(|i| start + i)
            .unwrap_or(body.len());
        let cand = body[start..end].trim();
        if is_plausible_tag(cand) {
            return Ok(cand.to_string());
        }
        from = start;
    }
    Err(format!(
        "HTML 里没有合法的 /releases/tag/ 链接（正文 {} 字节）",
        body.len()
    ))
}

/// 从探查正文里挖 tag（JSON 取 tag_name；HTML 走上面的多候选 + 合法性过滤）。
fn parse_tag(p: &Probe, body: &str) -> Result<String, String> {
    let tag = match &p.kind {
        ProbeKind::Json(f) => {
            let v: serde_json::Value =
                serde_json::from_str(body).map_err(|_| "无法解析 JSON 响应".to_string())?;
            f(&v).ok_or_else(|| "返回结构不符合预期".to_string())?
        }
        ProbeKind::HtmlTag | ProbeKind::Html => parse_tag_from_html(body)?,
        // 发布列表不是「一个 release 的 tag」，由 parse_release_list 单独处理。
        ProbeKind::JsonList => return Err("发布列表不该走 tag 解析".to_string()),
    };
    let tag = tag.trim().to_string();
    if tag.is_empty() {
        return Err("返回空 tag".to_string());
    }
    // 兜底闸：JSON 源同样可能被换成答非所问的实现（历史上就混进过一个返回
    // npm 包版本的源），形状不对就地拒掉，绝不带着它去拼直链。
    if !is_plausible_tag(&tag) {
        return Err(format!("tag 不合法: {tag:?}"));
    }
    Ok(tag)
}

/// 拉取某个 repo 的最新 tag。所有源**逐个**探查、先成功先得：任一源在自身超时内
/// 返回有效 tag 即胜出，坏源安静退场（每个源只花自己那一份超时），全程 -q 直连、
/// 更新探查固定 curl 直连，不读任何代理配置与端口。
///
/// **从并发改成逐个**（事故：「所有下载源下载失败」）。旧的并发同时打 8 个镜像 +
/// GitHub API 直连 ≈ 10 条请求，一次检查把同一份 API 文档同时问十遍：
/// api.github.com 匿名调用是**按 IP 每小时 60 次**限流的，镜像前缀代理转发的
/// 请求同样从限流池里扣，撞到 403/429 就整片源同时躺平；何况并发时**谁先回谁赢**，
/// 一个答非所问的源照样能抢跑。现在一个一个来，谁先成用谁，请求数降到个位数，
/// 限流基本碰不到；代价是全挂时要多花几份超时，由 PROBE_POOL_BUDGET 兜住。
fn fetch_latest_tag(repo: &str) -> Result<String, String> {
    let (_desc, tag) = probe_first(repo, tag_probes(repo), parse_tag)?;
    log_update(&format!("检查更新 {repo} 最新 tag: {tag}"));
    Ok(tag)
}

/// 所有源**逐个**探查、先成功先得：按源表顺序一个一个试，任一源取回正文且
/// parse 成功即胜出，剩下的不再取数（全败时逐条记日志）。返回 (胜出源名, 值)。
///
/// 这是「检查更新」与「工具下载」共用的取数骨架：GH_MIRRORS 前缀镜像、
/// GitHub 直连通道在这里统一调度，新增数据源只需
/// 往源表里加一条。parse 是 fn 指针（不捕获局部变量）。
///
/// **不再一源一线程同时开跑**（见 fetch_latest_tag 的事故说明）：并发探查把
/// 同一份文档同时问十遍，最容易撞 api.github.com 的匿名 60 次/小时限流，
/// 而且「谁先回谁赢」会让答非所问的源抢跑。逐个试把请求数压到个位数，代价是
/// 全挂时的耗时——用下面的「加速池预算」兜住。
///
/// **加速池预算**：源表顺序 = 优先级（国内加速 → 直连 → PS），前 8 条镜像标了
/// `.pool()`；累计耗时超过 PROBE_POOL_BUDGET 秒就放弃**剩下的**池内源（它们
/// 挂了也不会再活），curl 直连保底则一定试到底。正常情况下第一个源就赢，
/// 根本走不到这条分支。
const PROBE_POOL_BUDGET: u64 = 12; // 秒

fn probe_first<T>(
    ctx: &str,
    sources: Vec<Probe>,
    parse: fn(&Probe, &str) -> Result<T, String>,
) -> Result<(String, T), String> {
    if sources.is_empty() {
        return Err("没有可用源".to_string());
    }
    let start = Instant::now();
    let mut errors: Vec<String> = Vec::new();
    let mut skipped = 0usize;
    for s in sources {
        if s.pool && start.elapsed().as_secs() >= PROBE_POOL_BUDGET {
            skipped += 1;
            continue;
        }
        match probe_body(&s).and_then(|body| parse(&s, &body)) {
            Ok(v) => {
                log_update(&format!(
                    "探查 {ctx} {} 成功（{:.1}s）",
                    s.desc,
                    start.elapsed().as_secs_f64()
                ));
                return Ok((s.desc, v));
            }
            Err(e) => {
                log_update(&format!(
                    "探查 {ctx} {} 失败（{:.1}s）: {e}",
                    s.desc,
                    start.elapsed().as_secs_f64()
                ));
                errors.push(e);
            }
        }
    }
    if skipped > 0 {
        log_update(&format!(
            "探查 {ctx} 加速池预算用尽（{PROBE_POOL_BUDGET}s），跳过剩余 {skipped} 个镜像源"
        ));
    }
    // 具体失败原因已逐条 log_update；这里只给用户一句可行动的提示
    //（逐源错误已写日志，展开只会把状态栏撑成一条长串）。
    log_update(&format!("探查 {ctx} 全部源失败: {}", errors.join("；")));
    Err("网络错误（镜像与直连源均失败，请检查网络连接或加速工具如 Steam++）".to_string())
}

/// 拉取本软件自身最新版本号，生成状态栏消息 + 有新版本时的 tag。
fn fetch_latest_release() -> (String, Option<String>) {
    match fetch_latest_tag(SELF_REPO) {
        Ok(tag) => {
            let msg = version_message(&tag);
            if msg.contains("发现新版本") {
                (msg, Some(tag))
            } else {
                (msg, None)
            }
        }
        Err(e) => (format!("检查更新失败：{e}"), None),
    }
}

/// 根据 tag 与本地版本比较生成状态栏消息。
fn version_message(tag: &str) -> String {
    let latest = tag.trim_start_matches('v');
    if version_newer(latest, crate::app_version()) {
        // 「点这条」= 跳设置页顶部的更新横幅（下载按钮早搬到那儿了，原文案说
        // “点击下方按钮”已经指不到任何东西）。
        format!("发现新版本 {tag}，点这条跳设置页下载")
    } else {
        format!("已是最新版本 ({tag})")
    }
}

/// 下载 GitHub Release 最新版本的 exe 到指定目录，实时报告进度。
/// 返回 Ok(下载文件路径) 或 Err(错误信息)。
fn download_update(
    tag: &str,
    dest_dir: &Path,
    progress_tx: std::sync::mpsc::Sender<(u64, u64)>,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<String, String> {
    // 从 GitHub Release 里找 exe 直链。优先级：expanded_assets 资产片段
    // （github.com CDN、无限流、比 api.github.com 更易连通，且真的带下载链接）
    // → 标签页 HTML（有些镜像/缓存会直接把它渲染出来）→ 直拼直链（零请求保底）
    // → GitHub API 最低（仅前面都没拿到时兜底，成功可补字节数）。
    // 旧实现 API 优先：限流/被墙时每次下载都先撞 API 失败（HTTP 22），错误
    // 汇总里「源① API」长期打头误导；现在 API 降为最低优先级，curl 带 -f
    // 失败时透出真实报错，HTML 兜底成功则照常下载。
    let mut exe_info: Option<ExeAsset> = None;
    let mut api_err: Option<String> = None;
    // 源②主路径：取 expanded_assets 片段（标签页初始 HTML 的资产列表是
    // lazy-load 的 include-fragment，一个下载链接都没有，旧实现据此判定
    // 「HTML 必失败」——直接取那个片段才是有效源）。
    // 复用与「检查更新 / 工具下载」同一套镜像源探查：以前这段只裸 curl 直连
    // github.com，被墙时先白等 2×8s 再退到直拼直链，白白卡十几秒。
    // ponytail: 要百分比进度可另发一次 HEAD 取 Content-Length，或 API 仅补 size。
    match fetch_self_exe_asset(tag) {
        Ok((src, info)) => {
            log_update(&format!(
                "下载 源② HTML 命中（{src}）：{} ← {}",
                info.url, info.name
            ));
            exe_info = Some(info);
        }
        Err(e) => log_update(&format!("下载 源② HTML 全部源失败（转 API/直拼）：{e}")),
    }
    // 源①（已降为最低优先级）：仅 HTML 拿不到时才问 API，成功可补字节数。
    // 限流/被墙（curl HTTP 22）时此失败不再最先发生、不打头进错误汇总。
    if exe_info.is_none() {
        let api_url = format!(
            "https://api.github.com/repos/BeYourDreams/TUIProjectManager/releases/tags/{tag}"
        );
        let api_result = {
            let proxy = current_proxy();
            crate::net::get_bytes(&api_url, proxy.as_deref(), 8, 30)
        };
        match api_result {
            Ok((body, _)) => {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
                    for a in v["assets"].as_array().into_iter().flatten() {
                        let Some(name) = a["name"].as_str() else { continue };
                        if !name.ends_with(".exe") {
                            continue;
                        }
                        let Some(url) = a["browser_download_url"].as_str() else { continue };
                        exe_info = Some(ExeAsset {
                            url: url.to_string(),
                            name: name.to_string(),
                            size: a["size"].as_u64().unwrap_or(0),
                        });
                        break;
                    }
                }
                if exe_info.is_none() {
                    api_err = Some("GitHub API 响应中没有 exe 资产".to_string());
                    log_update("下载 源① API 成功但无 exe 资产");
                }
            }
            Err(e) => {
                log_update(&format!("下载 源① API 失败: {e}"));
                api_err = Some(format!("GitHub API 请求失败: {e}"));
            }
        }
    }
    // 源③保底：直拼直链，零网络请求，永远可用。GitHub 真实产物名是
    // tui-project-manager.exe（小写连字符，2026-09 实测一直如此）；历史曾用
    // TUIProjectManager.exe。两个候选都试，不依赖任何 API/页面解析。
    // HTML 已取的 info（真实文件名）优先。
    let (fallback, total) = match exe_info {
        Some(a) => (vec![(a.url, a.name)], a.size),
        None => (
            ["tui-project-manager.exe", "TUIProjectManager.exe"]
                .iter()
                .map(|f| {
                    (
                        format!(
                            "https://github.com/BeYourDreams/TUIProjectManager/releases/download/{tag}/{f}"
                        ),
                        f.to_string(),
                    )
                })
                .collect(),
            0,
        ),
    };
    // ── 候选下载链：国内镜像 + curl 直链，每个文件名下逐个尝试 ──
    //（见 download_chain）：一次只跑一条，坏源/停滞源花光自己的超时退场，下一条
    // 接着上。单个 fallback 失败再试下一个候选文件名。
    let mut parts: Vec<String> = Vec::new();
    for (url, name) in fallback {
        let candidates = candidate_chains(&url, prefer_mirror());
        log_update(&format!(
            "下载 {} 逐个尝试 {} 个候选链（tag={tag}，total={total}，镜像优先={}）",
            name,
            candidates.len(),
            prefer_mirror()
        ));
        // 用户取消时立即停止本轮尝试。
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("下载已取消".to_string());
        }
        match download_chain(
            &name,
            // 分片指纹带 tag：不同版本的 exe 分片不得互相续传（否则会把旧版
            // 前半截接到新版后半截上，拼出一个能过 PE 头校验却跑不起来的文件）。
            &shard_fp(tag),
            candidates,
            total,
            dest_dir,
            &progress_tx,
            cancel,
            looks_like_exe,
        ) {
            Ok(p) => {
                log_update(&format!("下载 成功：{name} → {p}"));
                return Ok(p);
            }
            Err(e) => {
                log_update(&format!("下载 失败：{name}：{e}"));
                parts.push(format!("{name}: {e}"));
            }
        }
    }
    // API 失败的真实原因（限流 403 等）并入汇总，不再被直拼兜底掩盖。
    if let Some(e) = &api_err {
        parts.push(format!("源① API: {e}"));
    }
    Err(format!("所有下载源失败：{}", parts.join("；")))
}

/// GitHub Release 加速镜像前缀（{mirror}{原始URL}）。仅作下载兜底，失败/坏包会被校验剔除。
// ponytail: 镜像会失效；坏了由 download_chain 校验+换链兜底，新增只改这一行。
const GH_MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghfast.top/",
    "https://gh-proxy.net/",
];

/// 下载分片的指纹（FNV-1a 64 → 8 位十六进制）：分片文件名里必须带上它。
///
/// **为什么**：分片文件原先只按 `{产物名}.c{i}.new` 命名，而产物名是常量
/// （`.pi-update.zip` / `tui-project-manager.exe`），于是不同 tag、不同资产
/// 名（opencode 的 avx2 版与 baseline 版）复用同一个分片，curl 的 `-C -`
/// 会把 A 包的前半截接上 B 包的后半截——拼出来的东西**尾部照样有
/// `PK\x05\x06`**（看起来合法），却是个谁也解不开/解出坏 exe 的包，还白烧
/// 一个 60MB 下载。指纹把「这批字节属于哪个 tag 的哪个资产」显式写进文件名，
/// 不同批次彻底隔离。
fn shard_fp(key: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    // 取高 32 位写进文件名：够区分版本/资产名，又不把临时文件名撑太长
    format!("{:08x}", (h >> 32) as u32)
}

/// 清掉同族产物名下**其它指纹**的残留分片（换 tag / 换资产名时上一批的半截
/// 文件）。这些文件既占磁盘（一个工具就可能压着几百 MB），又是下一轮 `-C -`
/// 把坏包续出来的原料。保留本轮指纹的分片（那是可用的断点续传进度）。
fn purge_other_shards(dest_dir: &Path, asset_name: &str, fp: &str) -> usize {
    let prefix = format!("{asset_name}.");
    let keep = format!("{prefix}{fp}.");
    let Ok(rd) = std::fs::read_dir(dest_dir) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        // 只动本族分片 / 未晋升的 .new，且必须不是本轮指纹的。
        if !name.starts_with(&prefix) || !name.ends_with(".new") || name.starts_with(&keep) {
            continue;
        }
        if let Some(p) = e.path().to_str() {
            if cleanup_file(p) {
                n += 1;
            }
            // 同步清掉 .fp sidecar，否则换批次后残留指纹会误判续传合法性。
            let fp_sidecar = format!("{p}.fp");
            let _ = cleanup_file(&fp_sidecar);
        }
    }
    if n > 0 {
        log_update(&format!("清理旧分片 {n} 个（{asset_name}，非本轮 {fp}）"));
    }
    n
}

/// 文件字节数（拿不到按 0 算）。
fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// 一条候选下载链：一个资产直链 + 通道 + 是否属镜像加速池。
#[derive(Debug)]
struct Chain {
    /// 完整 URL（镜像前缀已拼好，或原始 github.com 直链）。
    url: String,
    /// 属 GH_MIRRORS 加速池：逐个尝试时可按 DL_POOL_BUDGET 提前跳过剩下的池内
    /// 链；curl 直链保底一定试到底。
    pool: bool,
}

/// 候选链的 connect 超时（秒）：镜像给短的（挂了要快速退场——逐个尝试下 8 个死
/// 镜像不能各占 8s），直链与 PS 给长的（最后的保底，值得多等一会儿）。
const POOL_CONNECT_TIMEOUT: &str = "5";
const BACKUP_CONNECT_TIMEOUT: &str = "8";

/// 把一条资产直链铺成候选链：按 prefer_mirror 决定镜像与直连先后（都保留，失败换链）。
fn candidate_chains(url: &str, prefer_mirror: bool) -> Vec<Chain> {
    let mut mirrors: Vec<Chain> = GH_MIRRORS
        .iter()
        .map(|m| Chain { url: format!("{m}{url}"), pool: true })
        .collect();
    let direct = Chain { url: url.to_string(), pool: false };
    let mut out = Vec::with_capacity(mirrors.len() + 1);
    if prefer_mirror {
        out.append(&mut mirrors);
        out.push(direct);
    } else {
        out.push(direct);
        out.append(&mut mirrors);
    }
    out
}

/// 下载的「加速池干等预算」（秒）：**连续**这么久没从任何镜像链上拿到新字节，
/// 就放弃剩下的镜像链，直接走 curl 直链保底。串行化之后全挂时的耗时全靠
/// 它兜底（没有并发去「同时试」，8 个死镜像各吃一份 connect 超时会拖很久）。
///
/// 刻意按「干等」而不是总耗时计：某条镜像正下到一半（哪怕下了 40MB 才断流），
/// 说明链路本身是通的，此刻换链等于把已下的字节全扔掉重下一份；只有连不上、
/// 一字节都拿不到的镜像才该被预算砍掉。
const DL_POOL_BUDGET: u64 = 20;

/// 把某个候选链的单个 URL 下载到 dest_dir/{asset}.{fp}.c{i}.new，下完且过校验
/// 才 promote 为 {asset}.{fp}.new。返回 Ok(产物路径) 或 Err(具体失败原因)。
///
/// 同一份产物的候选链（镜像 → curl 直连）**逐个尝试**，
/// 一次只跑一条：请求与带宽都独占它，第一个下成功且过校验的即胜出。不是并发——
/// 事故「所有下载源下载失败」正是并发扇出造成的（见 GH_MIRRORS 上方说明：
/// 同时打 10 条请求撞 API 限流；带宽被平分后每条都跌破速度地板，一起被判死）。
///
/// 每条链的护栏：
///  - `--connect-timeout`：镜像 5s、直链 8s，挡连接挂死；
///  - `--speed-limit 4096 --speed-time 8`：持续 <4KB/s 达 8s 的僵尸源判死，
///    不让它把整轮的时间都占了（独占带宽时正常镜像远在这个地板之上）；
///  - 字节数对账 + validate（自更新 = looks_like_exe，pi/opencode =
///    looks_like_zip）：错误页 / 截断文件永不胜出，坏分片当场删掉；
///  - 失败/取消**保留**分片，下次续传；fp 带 tag + 资产名，绝不跨版本串包；
///  - 所有链共享同一个分片（进程内 HTTP 版）：换镜像不再回零，靠 `.fp`
///    sidecar 记录的 ETag/Last-Modified 保证只有同一份资源才续传。
///
/// 返回 Ok(下载文件路径) 或 Err(所有候选链失败的聚合)。
fn download_chain(
    asset_name: &str,
    fp: &str,
    candidates: Vec<Chain>,
    total: u64,
    dest_dir: &Path,
    progress_tx: &std::sync::mpsc::Sender<(u64, u64)>,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    validate: fn(&Path) -> bool,
) -> Result<String, String> {
    // 换批次前先清掉上一批的半截文件（别让它们占盘 + 续成坏包）。
    purge_other_shards(dest_dir, asset_name, fp);
    let new_name = format!("{asset_name}.{fp}.new");
    let dest_path = dest_dir.join(&new_name);
    let n = candidates.len();
    let mut errs: Vec<String> = Vec::new();
    let mut skipped = 0usize;
    // 「干等」计时起点：只有连续拿不到字节才累加预算（见 DL_POOL_BUDGET）。
    let mut dry_since = Instant::now();
    let start = Instant::now();
    for (i, ch) in candidates.iter().enumerate() {
        // 取消：立刻停，不再起下一条链。
        if cancel.load(Ordering::Relaxed) {
            return Err("下载已取消".to_string());
        }
        // 镜像池预算：干等太久就别在镜像上耗着了，curl 直链保底一定还会试。
        if ch.pool && dry_since.elapsed().as_secs() >= DL_POOL_BUDGET {
            skipped += 1;
            continue;
        }
        // 所有候选链共享同一分片：镜像 A 下到一半挂了，镜像 B 接着下，
        // 不再每条链各存一份 c{i}.new、换链回零。安全由 .fp sidecar 保证。
        let tmp = dest_path.clone();
        let ct = if ch.pool {
            POOL_CONNECT_TIMEOUT
        } else {
            BACKUP_CONNECT_TIMEOUT
        };
        let ct_secs: u64 = ct.parse().unwrap_or(if ch.pool { 5 } else { 8 });
        let kind = if ch.pool { "镜像" } else { "直连" };
        let before = file_len(&tmp);
        // ponytail: emit now (resume offset / connect phase) so UI shows progress before first chunk; ceiling: total may be 0 until server responds. Upgrade: propagate Content-Length from net::download_to.
        let _ = progress_tx.send((before, total));
        log_update(&format!(
            "下载 链 {i}/{n}（{kind}，第 {:.0}s，续传 {before} 字节）: {}",
            start.elapsed().as_secs_f64(),
            ch.url
        ));
        let proxy = current_proxy();
        let dl_cancel = cancel.clone();
        let tx = progress_tx.clone();
        let result = crate::net::download_to(
            &ch.url,
            proxy.as_deref(),
            ct_secs,
            // 总超时给足：30MB 的 exe / 60MB 的 zip 在慢链上也要下得完；
            // 停滞链靠 ureq per-read 超时 + 取消检查收手。
            600,
            &tmp,
            total,
            &dl_cancel,
            move |done, total_now| {
                let _ = tx.send((done, total_now));
            },
        );
        let got = file_len(&tmp);
        match result {
            Ok(_) => {}
            Err(e) if e == "下载已取消" => return Err(e),
            Err(e) => {
                errs.push(format!("{kind}失败（{e}，已下 {got} 字节）: {}", ch.url));
                continue;
            }
        }
        // 本链确实推了字节 → 干等预算重新计时（链路是通的，别急着换链）。
        if got > before {
            dry_since = Instant::now();
        }
        // 字节数对账：已知总字节数时，产物必须分毫不差。少 = 截断，
        // 多 = 续传时服务器没认 Range（把整个包又追加了一遍）——两种
        // 情况产物头尾都可能长得像模像样（zip 尾部 PK\x05\x06 在位），
        // 光看 looks_like_zip 拦不住，装上去才发现是个坏 exe。
        if total > 0 && got != total {
            let _ = std::fs::remove_file(&tmp);
            errs.push(format!(
                "{}: 字节数不符（收到 {got}，应为 {total}，疑似截断或续传重复追加）",
                ch.url
            ));
            continue;
        }
        // 源返回了非 exe/zip 产物（错误页 HTML / 截断文件）：视作该链失败，
        // 删其分片后试下一条链——坏源永不胜出，杜绝「替换失败: 下载文件损坏」
        // 反复出现（错误页体积小、并发时最容易被当成赢家）。
        if !validate(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            errs.push(format!(
                "{}: 文件损坏（产物校验失败，疑似错误页或截断）",
                ch.url
            ));
            continue;
        }
        // 分片本来就在 dest_path（跨链共享），没有 promote rename 的必要；
        // 只需删掉 .fp sidecar，标记这份产物已完成。
        let _ = std::fs::remove_file(format!("{}.fp", dest_path.to_string_lossy()));
        let final_size = file_len(&dest_path);
        let _ = progress_tx.send((final_size, total));
        return Ok(dest_path.to_string_lossy().into_owned());
    }
    if skipped > 0 {
        log_update(&format!(
            "下载 加速池干等预算用尽（{DL_POOL_BUDGET}s），跳过剩余 {skipped} 条镜像链"
        ));
    }
    if errs.is_empty() {
        return Err("无候选可启动".to_string());
    }
    // 错误汇总要能塞进状态栏：逐链原文可能有十来条，这里留头两条 + 末条（末条
    // 是最后试的保底链，最接近“现在到底卡在哪”），其余折成条数。log_update
    // 早已是空函数（不落盘），这句就是用户唯一能看到的原因，别把它撑成一行
    // 几千字符。
    Err(if errs.len() <= 3 {
        errs.join("；")
    } else {
        format!(
            "{}；……；{}（共 {} 条链失败）",
            errs[..2].join("；"),
            errs[errs.len() - 1],
            errs.len()
        )
    })
}

/// 带指数退避的 rename 重试。Windows 下杀软/Defender 实时扫描会短暂持有/// 删文件，被占用（刚被 kill 的落败 curl 进程句柄尚未释放）时退一小会重试。
/// 残留的 .c{i}.new 危害有 twofold：占安装目录空间；更要命的是下轮换个版本
/// 还会拿它们 -C - 续传，拼出坏包再被产物校验判死，白下载一次。
fn cleanup_file(path: &str) -> bool {
    for i in 0..5u32 {
        if std::fs::remove_file(path).is_ok() {
            return true;
        }
        if !std::path::Path::new(path).exists() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(120 * (i as u64 + 1)));
    }
    log_update(&format!("清理下载分片失败: {path}"));
    false
}

/// 带指数退避的 rename 重试。Windows 下杀软/Defender 实时扫描会短暂持有
/// 源或目标文件的句柄（未授予 FILE_SHARE_DELETE），rename 因此报拒绝访问
/// 源或目标文件的句柄（未授予 FILE_SHARE_DELETE），rename 因此报拒绝访问
/// （os error 5）；扫描大多几秒内结束，等待后重试即可成功。
/// progress_msg 每 report_every 次尝试通过 sink 报一条进度提示——注意消息
/// 不能含「失败」字样：自更新 UI 按该关键字复位 downloading 状态，会干扰安装。
/// sink 是消息出口（自更新 = 发状态栏通道；pi/opencode = 发工具事件通道），
/// 顺带负责唤醒重绘。
/// 返回 Ok(()) 或 deadline 耗尽时的最后一次错误。
fn retry_rename(
    src: &Path,
    dst: &Path,
    deadline: std::time::Duration,
    sink: &dyn Fn(&str),
    progress_msg: &str,
    report_every: usize,
) -> std::io::Result<()> {
    let start = std::time::Instant::now();
    let mut wait_ms: u64 = 300;
    let mut attempt = 0usize;
    loop {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                attempt += 1;
                log_update(&format!(
                    "替换 重试 rename {src:?}→{dst:?} 第 {attempt} 次失败: {e}"
                ));
                if report_every > 0 && attempt % report_every == 0 {
                    sink(&format!("{progress_msg}（等待系统释放…）"));
                }
                if start.elapsed() >= deadline {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
                wait_ms = (wait_ms * 2).min(2000);
            }
        }
    }
}

/// 把已下载的 .new 文件安装到正式名 exe，处理 Windows 下目标/源被占用的场景。
///
/// Windows 规则：运行中的映像文件允许 rename（Vista+），但禁止原地替换/删除。
/// 替换链路的任一步都可能撞上杀软瞬时句柄（拒绝访问 os error 5），因此：
/// 1) 快路径：直接 rename(.new → 正式名)，带 ~10s 退避重试等杀软释放；
/// 2) 慢路径：正式名仍被占用时，先 rename(正式名 → .old) 腾名（运行中的
///    映像也可 rename，.old 兼作旧版备份），再放入新文件——最后一步是
///    最常失败处（刚下载完的 .new 正被 Defender 扫描），给足 ~20s 重试；
/// 失败自动回滚，正式名始终可用。返回安装结果：Done 已装上；BadDownload
/// 产物损坏（可自动换源重下，并非重试 rename 能救）；Occupied 被占（只能稍后重试）。
#[derive(PartialEq)]
enum InstallOutcome {
    Done,
    BadDownload,
    Occupied,
}

/// install_update 会先做一遍 PE 头校验；工具更新装的是从 zip 里取出的 exe，
/// 同样适用（validate 已在下载层用过，这里是双保险）。
/// 消息统一走 sink 回调（自更新 = 状态栏通道；pi/opencode = 工具事件通道）。
fn install_update(
    new_file: &Path,
    final_path: &Path,
    old_path: &Path,
    sink: &dyn Fn(&str),
) -> InstallOutcome {
    // 0) 校验下载产物（MZ+PE 头）：镜像偶发返回错误页/截断文件，装上就无法启动。
    //    下载层已前置剔除坏源，这里双保险；失败上层会自动换源重下，无需用户手动干预。
    if !looks_like_exe(new_file) {
        let _ = std::fs::remove_file(new_file); // 删掉坏的，避免被 -C - 续传拼坏
        sink(&format!(
            "下载到损坏文件，已自动换源重新下载（{new_file:?} 非有效 exe）"
        ));
        return InstallOutcome::BadDownload;
    }
    // 1) 快路径：正式名空闲 → 直接替换。~10s 重试窗口：杀软/Defender 扫描
    //    刚下载完的 .new 或正式名副本（拒绝访问 os error 5），等它释放。
    if retry_rename(
        new_file,
        final_path,
        std::time::Duration::from_secs(10),
        sink,
        "正在替换 exe",
        4,
    )
        .is_ok()
    {
        return InstallOutcome::Done;
    }
    // 2) 慢路径：正式名仍被占用。先清掉旧 .old（避免 rename 目标被占，
    //    遇到杀软持有旧 .old 时也带重试等待），再把正式名 rename 走腾出
    //    名字；运行中的映像也允许 rename。
    for i in 0..10 {
        match std::fs::remove_file(old_path) {
            Ok(()) => break,
            Err(e) => {
                log_update(&format!("替换 清理旧 .old 第 {} 次失败: {e}", i + 1));
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }
    }
    if retry_rename(
        final_path,
        old_path,
        std::time::Duration::from_secs(8),
        sink,
        "正在挪开旧版本",
        4,
    )
    .is_err()
    {
        sink(&format!(
            "替换失败: 正式名 {final_path:?} 一直被其他进程占用（多为杀软扫描或另一个正在运行的实例），新文件保留在 {new_file:?}，请稍后重试"
        ));
        return InstallOutcome::Occupied;
    }
    // 3) 最后一步：把 .new 放进腾出的正式名。这是最常失败的一步——刚下载
    //    完的 .new 正被 Defender 实时扫描，给它 ~20s 重试窗口。
    match retry_rename(
        new_file,
        final_path,
        std::time::Duration::from_secs(20),
        sink,
        "正在放入新版本",
        4,
    ) {
        Ok(()) => InstallOutcome::Done,
        Err(e) => {
            // 回滚：把挪走的旧映像放回正式名，确保目录里始终有可用 exe。
            let _ = retry_rename(
                old_path,
                final_path,
                std::time::Duration::from_secs(5),
                sink,
                "正在回滚旧版本",
                5,
            );
            // 区分失败原因：20s 后仍失败，多半是 .new 被杀软长时间持有
            //（写打开再失败即源被占用，与目标名无关）。
            let src_locked = std::fs::OpenOptions::new()
                .write(true)
                .open(new_file)
                .is_err();
            if src_locked {
                sink(&format!(
                    "替换失败: 新文件 {new_file:?} 持续被其他进程占用（多为杀软/Defender 实时扫描），已回滚保留旧版本；请稍后重试，或将应用目录加入 Windows 安全中心排除项"
                ));
            } else {
                sink(&format!(
                    "替换失败: {e}（已自动回滚，正式名保留旧版本；新文件仍在 {new_file:?}）"
                ));
            }
            InstallOutcome::Occupied
        }
    }
}

/// 校验下载产物是完整的 Windows PE 可执行文件：MZ 头 + e_lfanew（0x3C 偏移）
/// → "PE\0\0" 头 + 体积下限。错误页 HTML / 空文件 / 只下载到前几 KB 的截断
/// 文件（带 MZ 头但无 PE 上下文）一律判否，防止装坏 exe。
fn looks_like_exe(p: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(p) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    // 真实 exe 至少数百 KB；错误页/未知 200 响应通常只有 `config.json` 大小级别。
    if meta.len() < 256 * 1024 {
        return false;
    }
    let mut dos = [0u8; 0x40]; // DOS 头（含 0x3C 处的 e_lfanew 偏移）
    if f.read(&mut dos).unwrap_or(0) < 0x40 {
        return false;
    }
    let e_lfanew = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]) as u64;
    if e_lfanew + 4 > meta.len() || f.seek(SeekFrom::Start(e_lfanew)).is_err() {
        return false;
    }
    let mut pe = [0u8; 4];
    f.read(&mut pe).unwrap_or(0) == 4 && &pe == b"PE\0\0"
}

/// 校验下载产物是完整的 zip：局部文件头 "PK\x03\x04"（空包是 "PK\x05\x06"）、
/// 中央目录结尾 "PK\x05\x06"（截断包致命）、体积下限（1MB）。
/// 工具（pi/opencode）的 release 产物就是 zip，不能沿用 looks_like_exe，
/// 否则好包会被当成损坏包。
fn looks_like_zip(p: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(p) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    // pi 的 windows-x64 压缩包 ~44MB、opencode ~62MB；1MB 足以挡住错误页/空包，
    // 又不会误杀小体积的合法资产。
    if meta.len() < 1024 * 1024 {
        return false;
    }
    let mut head = [0u8; 4];
    if f.read(&mut head).unwrap_or(0) < 4 || &head != b"PK\x03\x04" {
        return false;
    }
    // 末尾 64KB 内必须有中央目录结束记录：zip 尾部缺它说明下载被截断
    // （镜像断流/代理改写都会这样），装上去解不开。
    let tail_len = std::cmp::min(meta.len(), 64 * 1024) as u64;
    if f.seek(SeekFrom::End(-(tail_len as i64))).is_err() {
        return false;
    }
    let mut tail = vec![0u8; tail_len as usize];
    if f.read_exact(&mut tail).is_err() {
        return false;
    }
    tail.windows(4).any(|w| w == b"PK\x05\x06")
}

/// 从 GitHub Release 的资产列表 HTML 里抽全部资产直链，返回 (文件名, 下载 URL)。
///
/// **必须按 href 里给出的完整路径重建 URL**：GitHub 的 href 是
/// `/<owner>/<repo>/releases/download/<tag>/<name>`，旧实现只截取
/// `releases/download/` 之后的两段，再拼成 `https://github.com/releases/download/…`
/// ——owner/repo 整个丢了，拼出来的地址必然 404。也就是说这个 HTML 源从来没
/// 成功过（自更新的「源② HTML」与工具下载的「源② HTML」都白等一次超时）。
///
/// 输入既可以是标签页 HTML，也可以是 `releases/expanded_assets/<tag>` 片段
/// （后者才是真正带资产链接的那份，标签页初始 HTML 一个链接都没有——资产列表
/// 是 lazy-load 的 include-fragment）。
fn assets_from_html(html: &str, repo: &str, tag: &str) -> Vec<(String, String)> {
    const NEEDLE: &str = "releases/download/";
    let mut from = 0;
    let mut out: Vec<(String, String)> = Vec::new();
    let (want_owner, want_repo) = repo.split_once('/').unwrap_or(("", repo));
    while let Some(rel) = html[from..].find(NEEDLE) {
        let at = from + rel; // NEEDLE 在 html 里的绝对位置
        let start = at + NEEDLE.len();
        let rest = &html[start..];
        let end = rest
            .find(['\'', '\"', '<', '?', '\n', ' ', '\t', '\r'])
            .unwrap_or(rest.len());
        // 形如 {owner}/{repo}/{tag}/{asset}：owner/repo 在 NEEDLE **之前**
        // （href 可能是 /owner/repo/... 相对路径，也可能是完整 URL），得回看
        // 到属性起点才能取到；旧实现只截了 NEEDLE 之后的两段，把这两段丢了。
        let head_all = &html[..at];
        let hstart = head_all
            .rfind(['\'', '\"', '<', ' ', '\t', '\n', '\r'])
            .map(|i| i + 1)
            .unwrap_or(0);
        let hp: Vec<&str> = head_all[hstart..]
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let (owner, rpo) = (
            hp.len().checked_sub(2).and_then(|i| hp.get(i)).copied().unwrap_or_default(),
            hp.last().copied().unwrap_or_default(),
        );
        let parts: Vec<&str> = rest[..end].split('/').collect();
        if parts.len() == 2
            && parts[0] == tag
            && owner.eq_ignore_ascii_case(want_owner)
            && rpo.eq_ignore_ascii_case(want_repo)
        {
            out.push((
                parts[1].to_string(),
                format!("https://github.com/{owner}/{rpo}/{NEEDLE}{}/{}", parts[0], parts[1]),
            ));
        }
        from = start;
    }
    out
}

/// 一个待下载的 exe 资产。**用字段名而不是元组位置**。
///
/// 事故：曾经这里是 `Option<(String, String, u64)>` 且约定为「(文件名, URL, 字节数)」，
/// 而 `download_update` 那边按「(URL, 文件名, 字节数)」解构——两边都没写错，合起来
/// 正好**反了**。后果是自更新 100% 失败，而且症状极具迷惑性：
///  - `url` 字段拿到的是纯文件名 → 每条候选链都请求 `https://gh-proxy.com/tui-project-manager.exe`
///    → 10 条链全 404/403，看起来像「镜像全挂了」；
///  - `name` 字段拿到的是整条 URL → 临时分片名变成
///    `…/https://github.com/…/tui-project-manager.exe.<fp>.c0.new`（含 `:` 与 `/`），
///    Windows 上开不出这个文件 → `curl: (23) client returned ERROR on write`，
///    **进度永远停在 0**，正是用户看到的「卡在 0 然后失败」。
///  工具下载（pi/opencode）走 API 资产表那套，不经过这里，所以它们一直很快——
///  更显得「只有自更新坏了」。
struct ExeAsset {
    /// 可直接请求的完整 URL（自更新恒为 github.com release 直链，镜像由调用方拼前缀）。
    url: String,
    /// 纯文件名（**必须能当路径用**：不得含 `:` `/` 等分隔符），产物落盘与校验都用它。
    name: String,
    /// 已知总字节数（0 = 未知，例如 HTML 源不带长度）。
    size: u64,
}

/// 从 GitHub Release 的资产列表 HTML 里找 exe 下载直链（API 限流/被墙时兜底）。
/// 返回 `ExeAsset { size: 0 }`（HTML 不含字节数）；没有 exe 直链时 None。
fn exe_asset_from_html(html: &str, repo: &str, tag: &str) -> Option<ExeAsset> {
    assets_from_html(html, repo, tag)
        .into_iter()
        .find(|(_, name)| name.ends_with(".exe"))
        .map(|(name, url)| ExeAsset { url, name, size: 0 })
}

/// 自更新的 exe 直链探查：与检查更新（tag）、工具下载（资产表）完全同一套
/// 镜像源逻辑——GH_MIRRORS 前缀镜像 × 8 → curl 直连 **逐个尝试**，
/// 先成功者为准。返回 (胜出源名, `ExeAsset`)。
///
/// 页面选取：优先 `releases/expanded_assets/{tag}`（真带下载链接的那份），
/// 标签页只挂直连/PS（部分镜像会把 include-fragment 一起渲染出来，值得一试，
/// 但没必要 ×8 镜像重复拉同一页）。
fn fetch_self_exe_asset(tag: &str) -> Result<(String, ExeAsset), String> {
    let frag = format!("{SELF_REPO_PAGE}/releases/expanded_assets/{tag}");
    let page = format!("{SELF_REPO_PAGE}/releases/tag/{tag}");
    let mut sources: Vec<Probe> = Vec::new();
    for m in GH_MIRRORS {
        sources.push(
            Probe::new(&format!("{m}/资产片段"), format!("{m}{frag}"), ProbeKind::Html, 3, 6)
                .pool()
                .ctx(SELF_REPO, tag),
        );
    }
    sources.push(Probe::new("GitHub 资产片段", frag, ProbeKind::Html, 6, 12).ctx(SELF_REPO, tag));
    sources.push(Probe::new("GitHub 标签页", page.clone(), ProbeKind::Html, 6, 12).ctx(SELF_REPO, tag));
    probe_first(&format!("{tag} 自更新 exe 资产"), sources, |p, body| {
        exe_asset_from_html(body, &p.repo, &p.tag)
            .ok_or_else(|| "HTML 里没有 exe 直链".to_string())
    })
}

// ── 外部工具（pi / opencode）更新 ──────────────────────────────────────
//
// 自更新那套流水线（多源逐个探查 → 候选链逐个下载 .new → 解压 → install_update
// 三段式替换 .old/.new）原样复用，只在两处因工具而变：
//  1) 产物是 zip（pi-windows-x64.zip / opencode-windows-x64.zip），下载校验
//     换成 looks_like_zip，装上前必须解压；解开后的主产物 exe 才进替换链；
//  2) 目标不是本软件的 exe，而是 PATH 里找到的 pi.exe / opencode.exe——
//     安装目录 = 该 exe 所在目录，替换时可能正被本软件的内嵌终端会话占用，
//     这正是 install_update 慢路径（挪走 .old 腾名）要处理的情形。

/// 外部工具的更新目标描述。资产名模板按优先级排列，{arch} 运行时替换。
struct ToolSpec {
    /// 稳定 id（临时文件名/日志用）。
    id: &'static str,
    /// 状态栏按钮与消息里的显示名。
    label: &'static str,
    repo: &'static str,
    /// 本地 exe 名（同时是 zip 解压后要取出的主产物名）。
    exe_name: &'static str,
    /// 候选 release 资产名模板（Windows 压缩包），{arch} → x64 / arm64。
    asset_tpls: &'static [&'static str],
    /// 除 exe 外是否把解压出的整棵树覆盖同步进安装目录。pi 的 zip 含
    /// assets/native/theme/docs/examples 等运行期文件（新版可能新增或改名），
    /// 只换 exe 会与新版本对不上；opencode 的 zip 只含 exe，无需同步。
    /// 同步是**覆盖式**（不删旧文件），用户自装的 node_modules/扩展不受影响。
    sync_tree: bool,
    /// **未安装**时（同级目录/配置路径/PATH 都没找到 exe）新装到哪：true = 装进
    /// `<软件目录>\<工具名>\` 子目录，false = 平铺在软件同级目录。
    /// pi 的 zip 含整棵程序树（assets/native/theme/docs/node_modules…），平铺会把
    /// 软件目录弄脏、还和本软件的文件混在一起，故走子目录；opencode 的 zip 只含
    /// 一个 exe，平铺即可（也与「D:\agent\opencode.exe」的既有摆法一致）。
    fresh_in_subdir: bool,
}

const TOOL_SPECS: &[ToolSpec] = &[
    ToolSpec {
        id: "pi",
        label: "pi",
        repo: "earendil-works/pi",
        exe_name: "pi.exe",
        asset_tpls: &["pi-windows-{arch}.zip"],
        sync_tree: true,
        fresh_in_subdir: true,
    },
    ToolSpec {
        id: "opencode",
        label: "opencode",
        repo: "anomalyco/opencode",
        exe_name: "opencode.exe",
        // baseline 版是给无 AVX2 的老 CPU 准备的，主版本失败时再试。
        asset_tpls: &[
            "opencode-windows-{arch}.zip",
            "opencode-windows-{arch}-baseline.zip",
        ],
        sync_tree: false,
        fresh_in_subdir: false,
    },
];

/// Windows 资产名里的架构段：x86_64 → x64，aarch64 → arm64。
fn win_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    }
}

/// 该工具在本机的 Windows 压缩包候选名（按优先级，{arch} 已替换）。
fn tool_asset_names(spec: &ToolSpec) -> Vec<String> {
    spec.asset_tpls
        .iter()
        .map(|t| t.replace("{arch}", win_arch()))
        .collect()
}

/// 工具后台线程 → UI 线程的事件。
enum ToolEvent {
    /// 检查完成：本地版本（空 = 未检测到）+ 有新版本时的 tag + 安装目录
    /// （exe 所在目录，即后续下载/解压/替换的操作位置）。
    Checked {
        local: String,
        latest: Option<String>,
        install_dir: PathBuf,
        missing: bool,
    },
    /// 过程中的状态栏消息（下载/解压/替换）。
    Status(String),
    /// 下载进度 (已下载字节, 总字节，总数为 0 时只按已下载显示)。
    Progress(u64, u64),
    /// 下载 + 解压 + 替换全部完成（携带状态栏消息与装好的版本号）。
    Done { msg: String, version: String },
    /// 本轮任务结束（成功/失败/取消），UI 据此复位 downloading 状态。
    Finished,
}

/// 工具更新作业的最大尝试次数（自更新是无限重试，工具这边一次要重下
/// 60MB 量级的压缩包，封顶更合理）。
const MAX_TOOL_ATTEMPTS: u32 = 5;

/// 自更新下载的最大尝试次数。**原来是无限重试**：所有源都挂时每 3 秒重跑一
/// 轮 download_chain（10 条链）永远停不下来，而且 UI 看到含「失败」的状态栏
/// 文案就把 downloading 复位 → 「✕ 取消」按钮随之消失 → 用户**连按都按不到
/// 停止**（下载线程还在后台每 3 秒烧一次网）。现在：封顶 5 次 + 退避递增，
/// 收手后提示手动重试，取消始终有按钮可按。
const MAX_SELF_UPDATE_ATTEMPTS: u32 = 5;

/// 重试退避：3s → 6s → 12s → 24s → 封顶 30s。
fn retry_backoff(attempt: u32) -> std::time::Duration {
    let secs = 3u64.saturating_mul(1u64 << attempt.saturating_sub(1).min(4));
    std::time::Duration::from_secs(secs.min(30))
}

/// 下一次重试将采用的网络通道文案（与实际 set_net_override 的分支保持一致）。
fn retry_mode_label(attempt: u32) -> String {
    match attempt {
        1 => detect_proxy_url()
            .map(|u| format!("代理 {u}"))
            .unwrap_or_else(|| "代理（未检测到，回退直连）".to_string()),
        2 => "直连".to_string(),
        _ => "镜像".to_string(),
    }
}

/// 可中断的等待：`cancel` 一置位立刻返回（分片 100ms 睡，不做满全程）。
/// 返回 true = 期间被取消。原来的 `thread::sleep(3s)` 让「✕ 取消」最多 3 秒
/// 才生效，重试期间一直这样。
fn sleep_until_cancel(
    cancel: &std::sync::atomic::AtomicBool,
    total: std::time::Duration,
) -> bool {
    let mut left = total;
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        let step = left.min(std::time::Duration::from_millis(100));
        std::thread::sleep(step);
        left -= step;
    }
    cancel.load(Ordering::Relaxed)
}

/// 设置页折叠分区的 id（`settings_section` 的 `id_salt`）。列在这里是因为
/// 它们是**互斥**的：`open_settings_sec` 里只放得下一块，`settings_section` 每帧
/// 按它强制各块的开合，所以必须能拿到全量 id（见 `App::settings_section`）。顺序
/// 不影响行为，只是列出「设置」页的四大块。
const SETTINGS_SEC_IDS: [&str; 4] = [
    "settings_sec_cmds",
    "settings_sec_tool_dirs",
    "settings_sec_providers",
    "settings_sec_keys",
];


/// 设置页「供应商配置」区的页签表：(显示名, `model_settings_tab` 下标)。
///
/// oh-my-pi（下标 1）的供应商配置**已隐藏**，不在这儿列出；但下标原样保留不动，
/// 编辑缓冲 / 配置读写那套按 0=pi、1=omp、2=opencode 走的索引不用改。停在那张
/// 隐藏页签上时由 `providers_section_ui` 落回 pi。
const PROVIDER_TABS: [(&str, usize); 2] = [("pi 供应商配置", 0), ("opencode 供应商配置", 2)];

/// 单个工具的更新状态。install_dir 在检查线程里按 PATH 定位 exe 后回填。
struct ToolState {
    /// 本地版本（`--version` 解析结果，空 = 未检测到）。
    local: String,
    /// 有新版本时的 tag（下载按钮的标签）。
    latest: Option<String>,
    /// 正在下载/解压/替换。
    downloading: bool,
    /// 本机未检测到该工具（软件同级目录 / 配置路径 / PATH 都没有）：状态栏出
    /// 「⬇ 安装」按钮，装到 install_dir（软件同级目录），版本号点下去时现查。
    missing: bool,
    /// exe 所在目录（= 解压暂存、临时 zip、.old 备份都落在这里，同卷 rename）。
    install_dir: PathBuf,
    /// 本轮在装的 tag：作业非成功结束时用它把下载按钮重新点亮（可再点重试）。
    pending_tag: Option<String>,
    /// 下载进度文本（`42.1% (1.2 MB/2.8 MB)`）：画在设置页这个工具的按钮后面，
    /// **不占状态栏**（进度每秒刷十几次，挤在底部一行里既看不清也扰民）。
    progress: Option<String>,
    /// 我们亲手装上的那个 tag（Done 时记下）。当本地版本读不出来时
    /// （`--version` 输出认不出）拿它兜底，否则同一个 tag 会被反复当成
    /// 「有新版本」，按钮刚点完又冒出来。
    installed_tag: Option<String>,
}

impl ToolState {
    fn new() -> Self {
        Self {
            local: String::new(),
            latest: None,
            downloading: false,
            missing: false,
            install_dir: PathBuf::new(),
            pending_tag: None,
            progress: None,
            installed_tag: None,
        }
    }
}

/// 本软件 exe 所在目录（current_exe 的父目录；current_exe 可能是 unlock_exe
/// 改名后的 {name}.running 锁名，父目录一致，仍走 canonical_exe_path 归一）。
/// 没有任何硬编码路径：「打开软件目录」与工具查找都以它为准。
fn software_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(ClientApp::canonical_exe_path)
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// 本软件同级目录下 pi / opencode 的**预期路径**（逐工具两种摆法：
/// `<软件目录>\pi.exe` 与 `<软件目录>\pi\pi.exe`），全部由 current_exe 推得，
/// 不含任何硬编码盘符——换机器/换安装位置自动跟着变。这些路径即使当前不存
/// 在也照样写进配置（用户事后把 exe 丢进去就能被找到）；真正决定“显不显示
/// 下载按钮”的是检查时该文件是否真存在。
fn sibling_tool_paths() -> Vec<PathBuf> {
    let Some(dir) = software_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for spec in TOOL_SPECS {
        out.push(dir.join(spec.exe_name));
        out.push(dir.join(spec.id).join(spec.exe_name));
    }
    out
}

/// 未安装时的新装目录（纯函数，便于单测）：pi 进 `<软件目录>\pi\`，
/// opencode 平铺在软件同级目录。
fn tool_fresh_dir_in(app_dir: &Path, spec: &ToolSpec) -> PathBuf {
    if spec.fresh_in_subdir {
        app_dir.join(spec.id)
    } else {
        app_dir.to_path_buf()
    }
}

/// 未安装时的新装目录（运行期版）：以本软件 exe 所在目录为根，全部由
/// current_exe 推得，不含任何硬编码盘符。current_exe 取不到（理论上不会）时
/// 返回 None —— 没有目录可装，UI 也就不会给出安装入口。
fn fresh_tool_dir(spec: &ToolSpec) -> Option<PathBuf> {
    software_dir().map(|d| tool_fresh_dir_in(&d, spec))
}

/// 状态栏里一个工具该给什么下载入口。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ToolEntryKind {
    /// 不给按钮（已是最新且本软件目录里也有，或没处可装）。
    None,
    /// 升级：装到该工具当前所在目录（它现在跑在哪就更新哪份）。
    Update,
    /// 装到本软件同级目录：本机没装，或装在别处（PATH / 别的配置路径）而
    /// 本软件目录里没有 —— 后者也得给，否则这种机器上一个入口都没有。
    InstallFresh,
}

/// 状态栏入口的判定（纯函数，便于单测）：
/// `has_update` = 检查发现有新版；`missing` = 本机完全没检测到；
/// `fresh_present` = 本软件同级目录里已经有一份；`fresh_dir_ok` = 同级目录可写
/// （current_exe 取得到）。
///
/// 升级优先：有新版就更新现在跑的那份（换机器/改 PATH 都不会让用户丢配置）。
/// 已是最新时仍保留“装到本软件目录”入口：把工具收一份在本软件旁边，之后
/// 检查更新以这份为准，PATH 变了、全局安装被删都不影响。
fn tool_entry_kind(
    has_update: bool,
    missing: bool,
    fresh_present: bool,
    fresh_dir_ok: bool,
) -> ToolEntryKind {
    if has_update {
        return ToolEntryKind::Update;
    }
    if !fresh_dir_ok {
        // 拿不到本软件目录 → 只有“有新版”才有地方可写。
        return ToolEntryKind::None;
    }
    if missing || !fresh_present {
        ToolEntryKind::InstallFresh
    } else {
        ToolEntryKind::None
    }
}

/// 这一轮该工具会不会在设置页更新区画出入口（`tool_entry_button_ui` 同款判定）。
///
/// **必须把「正在下载」算作有入口**：下载按钮一点，`start_tool_download` 立刻把
/// `latest` 清成 None（tag 交给后台作业）；工具若就装在本软件同级目录
/// （opencode 就是 exe 旁边的 `opencode.exe`），此刻 has_update=false、
/// missing=false、fresh_present=true → [`tool_entry_kind`] 给 None。只按它判
/// “有没有入口”，`update_zone_ui` 的 `tools_pending` 会在下载**刚开始时变 false**
/// → 整块更新区（连同下载中的「⬇ opencode 下载中…」和「✕ 取消」按钮）整块消失，
/// 用户既看不到进度也**没法取消**（本程序自身那路把 `downloading` 计进了
/// `self_pending`，所以只有工具下载会犯这个毛病）。
fn tool_entry_visible(
    downloading: bool,
    has_update: bool,
    missing: bool,
    fresh_present: bool,
    fresh_dir_ok: bool,
) -> bool {
    downloading
        || !matches!(
            tool_entry_kind(has_update, missing, fresh_present, fresh_dir_ok),
            ToolEntryKind::None
        )
}

/// 工具 exe 路径并进「启动命令」列表的**判定**（纯函数，便于单测）。
#[derive(Debug, PartialEq, Eq)]
enum MergeHow {
    /// 已有等价的**可用**命令（`nvim` / `D:\x\nvim.exe` 同义），原样不动。
    Kept,
    /// 已有等价但**跑不起来**的命令（死路径，或本机没装的裸名 `pi`），已就地
    /// 换成新路径——不在列表里堆死条目。
    Replaced,
    /// 列表里没有，追加。
    Added,
}

impl std::fmt::Display for MergeHow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            MergeHow::Kept => "启动命令里已有",
            MergeHow::Replaced => "已替换失效的旧命令",
            MergeHow::Added => "已加入启动命令",
        })
    }
}

/// 把缺失的同级默认路径补进配置（已存在的不动，用户改过的不会被覆写）。
/// 返回 true = 配置有变化，需要落盘。
fn fill_default_tool_paths(config: &mut config::Config) -> bool {
    let defaults = sibling_tool_paths();
    if defaults.is_empty() {
        return false;
    }
    let mut changed = false;
    for p in defaults {
        let s = p.to_string_lossy().to_string();
        if !config.settings.tool_paths.iter().any(|d| d == &s) {
            config.settings.tool_paths.push(s);
            changed = true;
        }
    }
    changed
}

/// 工具 exe 的查找顺序（先到先用，同路径只留一条）：
///  1) 调用方给的条目（默认本软件所在目录 + 配置里的路径）：每一项可以是
///     **exe 完整路径**（文件名为当前工具的 exe 才收，否则跳过——同一列表里
///     混着 pi / opencode 的路径互不干扰），也可以是**目录**（则同时试
///     `<目录>\<exe>` 与 `<目录>\<工具名>\<exe>`，后者是 pi 目录安装的摆法）；
///  2) PATH 的各个目录（全局安装那份，路径均来自环境变量，不硬编码）。
/// 只拼路径不判存在，调用方取第一个 is_file 的（便于单测）。
fn tool_exe_candidates(
    exe_name: &str,
    sub_dir: &str,
    entries: &[PathBuf],
    path: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for entry in entries {
        if entry.as_os_str().is_empty() {
            continue;
        }
        // 有 .exe 扩展名 = 指向具体 exe；否则当目录用。
        if entry
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("exe"))
        {
            if entry.file_name().is_some_and(|n| n == exe_name) {
                push(entry.clone());
            }
            continue;
        }
        push(entry.join(exe_name));
        push(entry.join(sub_dir).join(exe_name));
    }
    // PATH 手动扫目录，不 spawn `where`——GUI 程序 spawn 控制台程序会闪黑窗；
    // 顺带避开 Git 自带 where.exe 的行为差异。
    if let Some(path) = path {
        for dir in std::env::split_paths(&path) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            push(dir.join(exe_name));
        }
    }
    out
}

/// 按 tool_exe_candidates 的顺序找工具 exe（第一个存在的文件即目标）。
fn find_tool_exe(spec: &ToolSpec, entries: &[PathBuf], use_path: bool) -> Option<PathBuf> {
    let cands = tool_exe_candidates(
        spec.exe_name,
        spec.id,
        entries,
        if use_path {
            std::env::var_os("PATH")
        } else {
            None
        },
    );
    cands.into_iter().find(|p| p.is_file())
}

/// 从一段输出里抠出版本号（首个「数字+点」形态的 token，去掉 v 前缀）：
/// pi --version → 0.87.1，opencode --version → 1.18.32。抠不到返回空串。
fn parse_version_token(text: &str) -> String {
    for tok in text.split(|c: char| {
        c.is_whitespace() || c == ',' || c == '(' || c == ')' || c == '"' || c == '\'' || c == '='
    }) {
        let t = tok.trim().trim_start_matches('v');
        // 至少一个点、全是数字/点、且以数字开头（排掉 "windows-x64" 之类）。
        if t.contains('.')
            && t.starts_with(|c: char| c.is_ascii_digit())
            && t.chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            return t.to_string();
        }
    }
    String::new()
}

/// 读工具本地版本：`<exe> --version`。失败/抠不出数字一律返回空串
/// （上层当作「版本未知」，不误报有更新）。
fn local_tool_version(exe: &Path) -> String {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW，不闪黑窗
    }
    let Ok(o) = cmd.output() else {
        return String::new();
    };
    let stdout = String::from_utf8_lossy(&o.stdout);
    let text = if stdout.trim().is_empty() {
        String::from_utf8_lossy(&o.stderr)
    } else {
        stdout
    };
    parse_version_token(&text)
}

/// 解压用 tar：Windows 钉死系统 bsdtar（C:\Windows\System32\tar.exe，自带 zip
/// 读取器）。PATH 里常见的 GNU tar（Git 自带）**不解 zip**（实测报 “This does
/// not look like a tar archive”），抽出来的是垃圾目录，必须避开。精简系统无此
/// 文件时回退 PATH。
#[cfg(windows)]
fn tar_bin() -> &'static str {
    const SYS_TAR: &str = "C:\\Windows\\System32\\tar.exe";
    if std::path::Path::new(SYS_TAR).exists() {
        SYS_TAR
    } else {
        "tar"
    }
}
#[cfg(not(windows))]
fn tar_bin() -> &'static str {
    "tar"
}

/// 解压 zip 到 dest（先清空 dest 再解）。系统 bsdtar 优先（快、零依赖），
/// 失败/缺失时明确报错。
/// 两条通道都在同进程 spawn 且 CREATE_NO_WINDOW，不闪黑窗。
fn extract_zip(zip: &Path, dest: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(dest);
    std::fs::create_dir_all(dest).map_err(|e| format!("创建解压目录失败: {e}"))?;
    let zip_s = zip.to_str().ok_or("压缩包路径含非 ASCII 字符")?;
    let dest_s = dest.to_str().ok_or("解压目录路径含非 ASCII 字符")?;
    // 源①系统 bsdtar。tar 对 zip 里的反斜杠/中文名兼容性不如 .NET，失败即退下一源。
    let mut cmd = std::process::Command::new(tar_bin());
    cmd.args(["-xf", zip_s, "-C", dest_s]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    match cmd.output() {
        Ok(o) if o.status.success() => return Ok(()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            log_update(&format!("解压 tar 失败: {err}"));
        }
        Err(e) => log_update(&format!("解压 tar 启动失败: {e}")),
    }
    // 兜底：PowerShell .NET 解压（只在系统 tar 不支持该包时使用）。
    #[cfg(windows)]
    let result = {
        let script = format!(
            "$ErrorActionPreference='Stop'; \
             Add-Type -AssemblyName System.IO.Compression.FileSystem; \
             [System.IO.Compression.ZipFile]::ExtractToDirectory('{zip}','{dest}')",
            zip = zip_s.replace('\'', "''"),
            dest = dest_s.replace('\'', "''"),
        );
        ps_run(&script)
            .map_err(|e| format!("解压失败: {e}"))
            .map(|_| ())
    };
    #[cfg(not(windows))]
    let result: Result<(), String> =
        Err("解压失败：系统 tar 不支持该压缩包".to_string());
    result
}

/// 资产表：name → (browser_download_url, 字节数)。
/// 带 size 是为了下载进度能显示百分比（HTML 源拿不到字节数）。
type AssetTable = std::collections::HashMap<String, (String, u64)>;

/// 把 API 响应里的 assets 数组收进资产表。
fn asset_table_from_json(v: &serde_json::Value) -> Result<AssetTable, String> {
    let mut out = AssetTable::new();
    for a in v["assets"].as_array().into_iter().flatten() {
        if let (Some(n), Some(u)) = (a["name"].as_str(), a["browser_download_url"].as_str()) {
            out.insert(n.to_string(), (u.to_string(), a["size"].as_u64().unwrap_or(0)));
        }
    }
    if out.is_empty() {
        // 空表当失败：否则「这个 tag 没有资产」会被当成「资产表拿到了」，
        // 后面的候选筛选一步也不会做，直接落到直拼直链。
        return Err("响应里没有 assets".to_string());
    }
    Ok(out)
}

/// 探查某个 tag 的资产表。**与检查更新完全同一套镜像源逻辑**（GH_MIRRORS
/// 前缀镜像 → GitHub curl 直连，逐个尝试先成功先得），两种正文形态：
///   1. `api.github.com/repos/{repo}/releases/tags/{tag}` → 资产表 + 字节数；
///   2. `github.com/{repo}/releases/expanded_assets/{tag}` → 资产列表片段
///      （标签页初始 HTML 里一个链接都没有，片段页才是真带链接的那份）。
///
/// 旧实现只直连 api.github.com 一次（connect 8s / max 15s），大陆机器上必然
/// 先白等 15 秒、再白等 15 秒拿标签页 HTML（且那份 HTML 解析出来还是 404 的
/// 假 URL），最后才落到直拼直链——检查更新明明能过镜像拿到 tag，一到下载就
/// 变成「先卡半分钟再慢慢下」。
fn fetch_release_assets(repo: &str, tag: &str) -> Result<(String, AssetTable), String> {
    let api_url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    let frag_url = format!("https://github.com/{repo}/releases/expanded_assets/{tag}");
    let gh_api: fn(&serde_json::Value) -> Option<String> = |v| v["tag_name"].as_str().map(str::to_string);
    let mut sources: Vec<Probe> = Vec::new();
    for m in GH_MIRRORS {
        sources.push(Probe::new(m, format!("{m}{api_url}"), ProbeKind::Json(gh_api), 3, 6).pool().ctx(repo, tag));
    }
    for m in GH_MIRRORS {
        sources.push(Probe::new(m, format!("{m}{frag_url}"), ProbeKind::Html, 3, 6).pool().ctx(repo, tag));
    }
    sources.push(Probe::new("GitHub API", api_url.clone(), ProbeKind::Json(gh_api), 6, 12).ctx(repo, tag));
    sources.push(Probe::new("GitHub 资产片段", frag_url.clone(), ProbeKind::Html, 6, 12).ctx(repo, tag));
    probe_first(&format!("{repo}@{tag} 资产表"), sources, parse_assets)
}

/// 从探查正文里收资产表（API 给 JSON，expanded_assets 片段给 HTML）。
fn parse_assets(p: &Probe, body: &str) -> Result<AssetTable, String> {
    match &p.kind {
        ProbeKind::Json(_) => {
            let v: serde_json::Value =
                serde_json::from_str(body).map_err(|e| format!("API 响应解析失败: {e}"))?;
            asset_table_from_json(&v)
        }
        _ => {
            let all = assets_from_html(body, &p.repo, &p.tag);
            if all.is_empty() {
                return Err("HTML 里没有资产链接".to_string());
            }
            Ok(all.into_iter().map(|(n, u)| (n, (u, 0))).collect())
        }
    }
}

/// 从资产表里挑该工具的 Windows 压缩包，按优先级返回 (名, URL, 字节数)。
///
/// 先按模板精确命中（pi-windows-x64.zip / opencode-windows-x64.zip …），
/// 模板没命中就在表里**按形态发现**：名字含 windows + 本机架构 + .zip 即算
/// 候选，按「普通版 → baseline/兼容版」排序。没有这一步的话，上游把产物名
/// 改成 pi-windows-x64-gnu.zip / opencode_windows_x64.zip 之类，就得跟着改
/// 代码才能下载——而资产表明明就在手里。checksums / 源码包 / 其它架构一律排除。
fn pick_tool_assets(table: &AssetTable, names: &[String]) -> Vec<(String, String, u64)> {
    let mut out: Vec<(String, String, u64)> = Vec::new();
    let mut push = |n: &str| {
        // 模板命中过的名字不再被「发现」段重复收一遍（否则同一个资产多探两轮）
        if out.iter().any(|(rn, _, _)| rn == n) {
            return;
        }
        if let Some((u, s)) = table.get(n) {
            out.push((n.to_string(), u.clone(), *s));
        }
    };
    for n in names {
        push(n); // 源①：模板精确命中（保留模板顺序）
    }
    // 源①补：形态发现（模板名对不上也不至于整个下载不了）。
    let arch = win_arch();
    let mut discovered: Vec<(u8, &String)> = Vec::new();
    for (n, _) in table {
        let low = n.to_ascii_lowercase();
        if !low.ends_with(".zip") || !low.contains("windows") || !low.contains(arch) {
            continue;
        }
        if ["checksum", "sha256", "sbom", "source"].iter().any(|k| low.contains(k)) {
            continue;
        }
        let compat = low.contains("baseline") || low.contains("gnu") || low.contains("musl");
        discovered.push((u8::from(compat), n));
    }
    discovered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    for (_, n) in discovered {
        push(n);
    }
    out
}

/// 一个 release 的 (tag, 资产表)。
type ReleaseEntry = (String, AssetTable);

/// 解析 `/releases` 发布列表（JSON 数组，每个元素的 `assets` 内联在响应里）：
/// 收成「按新到旧」的 (tag, 资产表) 序列。
///
/// GitHub 的 `/releases` 本来就按 `created_at` 降序返回，所以**保留原序**即
/// 「新 → 旧」；不去自己比版本号——那正是本次事故的教训：跨版本线（npm 包版本
/// vs Release tag）比出来的「新」是假的。
fn parse_release_list(body: &str) -> Result<Vec<ReleaseEntry>, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("发布列表解析失败: {e}"))?;
    let arr = v.as_array().ok_or("发布列表不是数组".to_string())?;
    let mut out = Vec::new();
    for r in arr {
        let Some(tag) = r["tag_name"].as_str() else { continue };
        // draft / prerelease 不进候选：它们可能压根没发 Windows 包。
        if r["draft"].as_bool().unwrap_or(false) || r["prerelease"].as_bool().unwrap_or(false) {
            continue;
        }
        // asset_table_from_json 对空 assets 返 Err（这是刻意的），这里单个
        // release 没资产时跳过即可，整列表为空才判失败。
        if let Ok(table) = asset_table_from_json(r) {
            out.push((tag.to_string(), table));
        }
    }
    if out.is_empty() {
        return Err("发布列表里没有可用 release".to_string());
    }
    Ok(out)
}

/// 拉取仓库的发布列表（新 → 旧）。同样走 GH_MIRRORS 镜像（逐个试）+ curl 直连，
/// 与 `fetch_release_assets` 同一套骨架。
fn fetch_release_list(repo: &str) -> Result<Vec<ReleaseEntry>, String> {
    let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=20");
    let mut sources: Vec<Probe> = Vec::new();
    for m in GH_MIRRORS {
        sources.push(Probe::new(m, format!("{m}{api_url}"), ProbeKind::JsonList, 3, 6).pool().ctx(repo, ""));
    }
    sources.push(Probe::new("GitHub API", api_url.clone(), ProbeKind::JsonList, 6, 12).ctx(repo, ""));
    #[cfg(not(windows))]
    let _ = api_url;
    probe_first(&format!("{repo} 发布列表"), sources, |_p, body| parse_release_list(body))
        .map(|(_, v)| v)
}

/// 从发布列表里挑**最新且确实带该工具 Windows 压缩包**的 tag。
///
/// 这是 tag 探查的权威兜底：`tag_probes` 是「先成功先得」的快查询，任何一个源
/// 答错就会把错 tag 带进整条下载链（拼出的直链必然 404，11 条候选链 × 5 次
/// 重试 = 白烧几百 MB + 几分钟干等）。这里用**产物存在性**当判据：不信任任何
/// 源报上来的 tag，只认「那个 release 里真的躺着我们要的 zip」的 tag。
///
/// 纯函数：GitHub 已按新到旧排好序，返回第一个能挑出 Windows 压缩包的即可
/// （跳过 `tag`，下载端还要比对不重下）。
fn pick_release_tag_with_assets(
    releases: &[ReleaseEntry],
    names: &[String],
) -> Option<String> {
    releases
        .iter()
        .find(|(_, table)| !pick_tool_assets(table, names).is_empty())
        .map(|(tag, _)| tag.clone())
}

/// 工具下载的失败：区分「重下一次可能就好」（网络）与「重下多少次都是同一个
/// 坏结果」（结构性问题）。后者不重试——工具包 44~62MB，重试 5 次就是白烧
/// 300MB 流量 + 几分钟干等，用户看到的还是同一个错。
#[derive(Debug, Clone)]
struct ToolErr {
    msg: String,
    /// 结构性失败：换源重下无意义（产物名不存在 / 包解不开 / 校验不过）。
    structural: bool,
}

impl ToolErr {
    fn net(msg: impl Into<String>) -> Self {
        Self { msg: msg.into(), structural: false }
    }
    fn structural(msg: impl Into<String>) -> Self {
        Self { msg: msg.into(), structural: true }
    }
}

impl From<String> for ToolErr {
    fn from(msg: String) -> Self {
        Self::net(msg)
    }
}

/// 下载工具 zip 产物到 {install_dir}/.{id}-update.{fp}.zip.{fp}.new。
///
/// 直链解析：资产表（**与检查更新同一套镜像源** + expanded_assets 片段）
/// → 模板没命中就在表里按形态发现 → 都不行才直拼约定 URL（零请求保底）。
/// 解析出直链后同样是「国内镜像 × 8 → curl 直链」逐个尝试
/// （与自更新同一个 download_chain，只是校验函数换成 looks_like_zip）。
/// 返回 (zip 路径, 资产字节数)。
///
/// **tag 自愈**：传进来的 tag 只当作「探查来的候选」，本函数会先拿它探一次
/// 资产表；探不到（错的 tag 在 GitHub 上直接 404）或探到的表里没有我们要的
/// Windows 压缩包时，用发布列表把 tag 重新锚定到「真的带着产物」的那一个。
/// 这一步专门收拾 `tag_probes` 里任何一个源报错的情况——错 tag 拼出的直链必
/// 404，11 条候选链 × 5 轮重试就是几百 MB 白流量和几分钟干等，而多花的代价
/// 只是失败路径上一次发布列表请求（约百来 KB）。探查正常时不额外发请求。
///
/// 返回 (zip 路径, 资产字节数, **实际下载用的 tag**)。
fn download_tool_archive(
    spec: &ToolSpec,
    tag: &str,
    dest_dir: &Path,
    progress_tx: &std::sync::mpsc::Sender<(u64, u64)>,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(PathBuf, u64, String), ToolErr> {
    let names = tool_asset_names(spec);
    // 资产表（镜像逐个试，与检查更新同一套源）。
    let mut tag = tag.to_string();
    let mut table: Option<AssetTable> = None;
    match fetch_release_assets(spec.repo, &tag) {
        Ok((src, t)) => {
            log_update(&format!("工具下载 {} 资产表来自 {src}（{} 项）", spec.label, t.len()));
            table = Some(t);
        }
        Err(e) => log_update(&format!("工具下载 {} 资产表探查失败（仍走直拼兜底）: {e}", spec.label)),
    }
    // 拿不到资产表、或表里没有我们要的压缩包 → tag 很可能报错了，用发布列表
    // 重新锚定。发布列表本身就内联了每个 release 的 assets，换 tag 的同时把
    // 资产表一起接过来，省掉第二次探查。
    if table.as_ref().is_none_or(|t| pick_tool_assets(t, &names).is_empty()) {
        match fetch_release_list(spec.repo) {
            Ok(releases) => match pick_release_tag_with_assets(&releases, &names) {
                Some(fixed) if fixed != tag => {
                    log_update(&format!(
                        "工具下载 {}：tag {tag} 取不到 Windows 压缩包，改用 {fixed}",
                        spec.label
                    ));
                    table = releases
                        .iter()
                        .find(|(tg, _)| *tg == fixed)
                        .map(|(_, t)| t.clone());
                    tag = fixed;
                }
                _ => {}
            },
            Err(e) => log_update(&format!("工具下载 {} 发布列表兜底失败: {e}", spec.label)),
        }
    }
    // 资产表里挑出候选；表没拿到就空着（下面直拼兜底）。
    let mut resolved: Vec<(String, String, u64)> =
        table.as_ref().map(|t| pick_tool_assets(t, &names)).unwrap_or_default();
    // 「有资产表但一个可用压缩包都挑不出」= 产物名/产物线对不上，与网络无关。
    let no_asset = table.is_some() && resolved.is_empty();
    // 兜底：表里没给出的模板名按约定 URL 直拼（零请求，镜像前缀照打）。
    for n in &names {
        if !resolved.iter().any(|(rn, _, _)| *rn == *n) {
            resolved.push((
                n.clone(),
                format!(
                    "https://github.com/{}/releases/download/{}/{}",
                    spec.repo, tag, n
                ),
                0,
            ));
        }
    }
    let mut errs: Vec<String> = Vec::new();
    for (name, url, total) in resolved {
        if cancel.load(Ordering::Relaxed) {
            return Err(ToolErr::net("下载已取消"));
        }
        let candidates = candidate_chains(&url, prefer_mirror());
        let asset_name = format!(".{}-update.zip", spec.id);
        log_update(&format!(
            "工具下载 {} {name} 逐个尝试 {} 个候选链（tag={tag}，镜像优先={}）",
            spec.label,
            candidates.len(),
            prefer_mirror()
        ));
        match download_chain(
            &asset_name,
            // 分片指纹 = tag + 资产名：opencode 的 avx2 版与 baseline 版、
            // 以及不同 tag 之间，分片绝不互相续传（旧的分片名只按工具 id 命名，
            // `-C -` 会把两个不同的包首尾拼起来，尾部还照样有 PK\x05\x06，
            // 能过 looks_like_zip 却装出坏 exe）。
            &shard_fp(&format!("{tag}/{name}")),
            candidates,
            total,
            dest_dir,
            progress_tx,
            cancel,
            looks_like_zip,
        ) {
            Ok(p) => {
                log_update(&format!("工具下载 成功：{} {name} → {p}", spec.label));
                // 带上**实际用的** tag：自愈可能把它改过，调用方要按它报版本，
                // 否则装的是新版本、状态栏却写着一个下不下来的错版本号。
                return Ok((PathBuf::from(p), total, tag));
            }
            Err(e) => {
                log_update(&format!("工具下载 失败：{} {name}：{e}", spec.label));
                errs.push(format!("{name}: {e}"));
            }
        }
    }
    // 全败。分类只看「**我们手上有没有一个真的能用的直链**」：
    //  - 资产表拿到了却一个可用压缩包都挑不出（no_asset）→ 结构性：tag 已在上面
    //    用发布列表兜底过，仍挑不出说明上游真的改了产物名。换源重下多少次都是
    //    同一个结果（重试一次 = 再烧一个 60MB），不重试。
    //  - 其余（表里明明有产物、只是所有源都连不上 / 校验不过）→ 网络问题，
    //    值得按节奏重试。旧实现只拿 `table_ok`（=表取到了）判结构性，于是镜像
    //    集体超时这种纯网络故障也被判成「不再重试」，用户干等一轮就收手。
    let detail = format!("所有下载源失败：{}", errs.join("；"));
    if no_asset {
        return Err(ToolErr::structural(format!(
            "{detail}（已拿到 {tag} 的资产表，但里面没有 Windows 压缩包，上游可能改了产物名）"
        )));
    }
    Err(ToolErr::net(detail))
}

/// 暂存目录里找主 exe。发布方把整包套一层同名目录（pi-windows-x64/pi.exe）是
/// 常见做法，原实现只认 `stage/pi.exe`，一遇到就从「包结构不符」重下 5 次
/// 44MB 压缩包，最后还是同样的错。这里最多下探 MAX_EXE_DEPTH 层，找不到再说。
const MAX_EXE_DEPTH: usize = 3;

fn find_exe_in_stage(stage: &Path, exe_name: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, exe_name: &str, depth: usize) -> Option<PathBuf> {
        let direct = dir.join(exe_name);
        if direct.is_file() {
            return Some(direct);
        }
        if depth == 0 {
            return None;
        }
        let mut subs: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subs.sort(); // 目录序稳定：多个候选包时结果可复现
        subs.into_iter().find_map(|d| walk(&d, exe_name, depth - 1))
    }
    walk(stage, exe_name, MAX_EXE_DEPTH)
}

/// 把解压暂存目录里除主 exe 外的全部内容覆盖同步进安装目录（pi 用）。
/// 覆盖式：同名文件覆盖、缺失目录新建，**不删**任何已有内容——用户自装的
/// node_modules / 自定义 theme 等一律保留。返回失败条目数。
fn sync_tree(stage: &Path, install_dir: &Path, skip_name: &str) -> usize {
    fn walk(stage: &Path, rel: &Path, install_dir: &Path, skip_name: &str, fails: &mut usize) {
        let Ok(rd) = std::fs::read_dir(stage) else {
            *fails += 1;
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name_s = name.to_string_lossy().into_owned();
            // 顶层的主 exe 已经由 install_update 装好了，跳过（它已不在 stage 里）。
            if rel.as_os_str().is_empty() && name_s == skip_name {
                continue;
            }
            let src = e.path();
            let dst = install_dir.join(rel.join(&name));
            if src.is_dir() {
                if std::fs::create_dir_all(&dst).is_err() {
                    *fails += 1;
                    continue;
                }
                walk(&src, &rel.join(&name), install_dir, skip_name, fails);
            } else if std::fs::copy(&src, &dst).is_err() {
                log_update(&format!("工具同步文件失败: {:?} → {dst:?}", src));
                *fails += 1;
            }
        }
    }
    let mut fails = 0;
    walk(stage, Path::new(""), install_dir, skip_name, &mut fails);
    fails
}

/// 把探查来的 tag **锚定到「真的带着该工具 Windows 压缩包」的那个 release**。
///
/// `tag_probes` 是「先成功先得」的快查询，**任何一个源报上来的 tag 都不作数**：
/// 它可能是 HTML 模板碎片、错误页、或者历史上混进来的「答非所问的版本源」
/// （jsDelivr 返回的是 npm 包版本，opencode 那边是 `2.0.20` 而 Release tag 是
/// `v1.18.33`）。这类 tag 有两个害处：
///  1. `version_newer` 恒真 → 状态栏/设置页反复冒出一个**点下去必定 404** 的
///     「有新版本」；
///  2. 下载端拼出的直链必然 404。
///
/// 判据只用**产物存在性**：拿 tag 探一次资产表，表里有我们要的 Windows 压缩包
/// 才认；否则用 `/releases` 发布列表（新 → 旧）找到第一个真带产物的 tag。
/// 探查正常时**不发第二个请求**（资产表探查就是那一个，命中即返回原 tag）；
/// 网络全挂时保持原样（不把「网络故障」升级成「报了个假版本号」，重试会再来）。
///
/// 检查阶段也跑这一层，是为了让**错误版本号根本没有机会显示到 UI 上**——
/// 之前只有下载端自愈，用户看到的是「检测出 X，点下载却失败」，正是本次事故的
/// 完整形状。代价是每次检查多一次镜像请求（命中即止）。
fn anchor_tag_on_assets(spec: &ToolSpec, probed: String) -> String {
    let names = tool_asset_names(spec);
    // 判据一：这个 tag 的 release 里真的有我们要的 Windows 压缩包 → 认，不多发请求。
    let suspect = match fetch_release_assets(spec.repo, &probed) {
        Ok((src, table)) if !pick_tool_assets(&table, &names).is_empty() => {
            log_update(&format!(
                "工具检查 {}: tag {probed} 带 Windows 压缩包（资产表来自 {src}）",
                spec.label
            ));
            false
        }
        Ok((src, _)) => {
            log_update(&format!(
                "工具检查 {}: tag {probed} 的资产表（{src}）里没有 Windows 压缩包，重新锚定",
                spec.label
            ));
            true
        }
        Err(e) => {
            log_update(&format!(
                "工具检查 {}: tag {probed} 资产表探查失败（{e}），尝试用发布列表纠正",
                spec.label
            ));
            true
        }
    };
    if !suspect {
        return probed;
    }
    // 判据二：发布列表（新 → 旧）里第一个真带产物的 tag。
    match fetch_release_list(spec.repo) {
        Ok(releases) => {
            if let Some(fixed) = pick_release_tag_with_assets(&releases, &names)
                && fixed != probed
            {
                log_update(&format!(
                    "工具检查 {}: tag {probed} → {fixed}（后者真带产物）",
                    spec.label
                ));
                return fixed;
            }
        }
        Err(e) => log_update(&format!(
            "工具检查 {}: 发布列表兜底失败（{e}），仍用 {probed}",
            spec.label
        )),
    }
    probed
}

/// Ctrl+(Shift+)Tab 的落点：**只在页签栏里的页签之间循环，不碰首页**。
///
/// 旧实现是在整个 `tabs` 上做 `(current ± 1) % len`，于是快捷键会把人从第一个
/// 项目页签直接甩到「首页」——首页是**页面**不是**页签**，手不离键盘想回到项目里
/// 得再按一下，很容易在首页与项目之间来回弹。（当时「设置」也是常驻页签，一并
/// 被卷进来；现在设置是右下角浮层，压根不在 `tabs` 里。）
///
/// 规则（`fwd` = Ctrl+Tab 前进，`false` = Ctrl+Shift+Tab 后退）：
///  - 候选集 = 除 `Home` 外的全部页签（会话页签 + 重启/切换期间的
///    `Placeholder` 占位页签——占位页签就是一个真实的位置，允许落上去）；
///  - 当前页已在候选集里 → 在**候选集内部**走一步（不是整个 tabs 走一步）；
///  - 当前页是首页 → 前进跳候选集**第一个**、后退跳**最后一个**，
///    第一次按就能进页签区，但**永远不会落在首页上**；
///  - 候选集为空（还没开过任何项目）→ None，按键不做事。
///
/// 纯函数（只读 tabs，不碰 self），便于单测钉住行为。
fn tab_cycle_target(tabs: &[Tab], current: usize, fwd: bool) -> Option<usize> {
    let ring: Vec<usize> = (0..tabs.len())
        .filter(|i| !matches!(tabs[*i], Tab::Home))
        .collect();
    if ring.is_empty() {
        return None;
    }
    let Some(pos) = ring.iter().position(|i| *i == current) else {
        return Some(if fwd { ring[0] } else { *ring.last()? });
    };
    let n = ring.len();
    // 后退 = 逆序一步（(pos + n - 1) % n）；只有一个页签时原地不动。
    Some(ring[(pos + if fwd { 1 } else { n - 1 }) % n])
}

/// 页签栏滚轮 → 切页步数（纯函数，一格一步；触摸板连续位移约 40 点一步）。
/// 方向沿用旧的页签条横滚：向下滚去后面的页签，向上滚回前面的（含首页）。
///
/// 用 raw_input_hook 统计的原始档位（见 terminal::Wheel），不是 egui 的
/// smooth_scroll_delta：后者把一格摊到几十帧，按帧判会连跳好几个页签。
fn tab_wheel_steps(wheel: terminal::Wheel) -> i32 {
    let steps = -(wheel.notches.round() + (wheel.pad / 40.0).round());
    (steps as i32).clamp(-8, 8)
}

/// 右键批量关闭的页签下标范围：首页 0 永不参与；左/右以右键点中的页签为界。
fn tab_close_indices(scope: CloseScope, clicked: usize, len: usize) -> std::ops::Range<usize> {
    match scope {
        CloseScope::All => 1..len,
        CloseScope::Left => 1..clicked.min(len),
        CloseScope::Right => clicked.saturating_add(1).min(len)..len,
    }
}

/// 滚轮切页目标：在整条页签栏上循环，0（首页）也在环里（纯函数）。
/// Ctrl+Tab 故意排除首页（见 tab_cycle_target），滚轮不排除。
fn tab_wheel_target(tabs: &[Tab], current: usize, steps: i32) -> Option<usize> {
    if tabs.is_empty() || steps == 0 {
        return None;
    }
    let n = tabs.len() as i32;
    let cur = (current as i32).clamp(0, n - 1);
    Some((cur + steps).rem_euclid(n) as usize)
}

/// 检查单个工具（pi / opencode）的新版本：按 tool_dirs（默认本软件所在目录）
/// → PATH 定位 exe → `--version` 读本地版本 → 复用自更新的多源逐个探查拿
/// 最新 tag → **按产物存在性锚定 tag**（`anchor_tag_on_assets`）→
/// version_newer 比较。找不到 exe（未安装）时**仍然给出下载入口**：
/// 安装目录取「软件同级目录」（pi 走同名子目录），latest 留空由下载作业自己
/// 解析最新 tag（这样即便检查时网络不通也还有安装按钮，不用等下次检查）。
fn check_tool_update(idx: usize, dirs: Vec<PathBuf>, use_path: bool) -> ToolEvent {
    let spec = &TOOL_SPECS[idx];
    let Some(exe) = find_tool_exe(spec, &dirs, use_path) else {
        let install_dir = fresh_tool_dir(spec).unwrap_or_default();
        log_update(&format!(
            "检查更新 {}: 目录 {dirs:?}{} 中均未找到 {}，改为提供一键安装到 {install_dir:?}",
            spec.label,
            if use_path { " 与 PATH" } else { "" },
            spec.exe_name
        ));
        return ToolEvent::Checked {
            local: String::new(),
            latest: None,
            install_dir,
            missing: true,
        };
    };
    let install_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let local = local_tool_version(&exe);
    log_update(&format!(
        "检查更新 {}: 本地 {local}（{exe:?}），安装目录 {install_dir:?}",
        spec.label
    ));
    match fetch_latest_tag(spec.repo) {
        Ok(tag) => {
            // 锚定：探查来的 tag 只是「某个源报上来的」，不确认它真带着我们要的
            // 产物就直接拿去比较版本，UI 上就会出现一个点下去必定 404 的版本号
            // （事故现场：报上来的是 npm 包版本 2.0.20，Release tag 却是 v1.18.33）。
            let tag = anchor_tag_on_assets(spec, tag);
            let latest = tag.trim_start_matches('v').to_string();
            // 本地版本读不出来时只报「已是最新」不如报「有更新」：点下载也就是
            // 装最新版，不会出事；反过来误报「有更新」不了才是真的漏升级。
            let newer = local.is_empty() || version_newer(&latest, &local);
            ToolEvent::Checked {
                local,
                latest: newer.then_some(tag),
                install_dir,
                missing: false,
            }
        }
        Err(e) => {
            log_update(&format!("检查更新 {} 失败: {e}", spec.label));
            ToolEvent::Checked {
                local,
                latest: None,
                install_dir,
                missing: false,
            }
        }
    }
}

/// 工具更新的后台作业：下载 → 解压 → 备份 .old → 替换 → 同步其余文件 →
/// 清理暂存。失败按 代理→直连→镜像 切换重试，超过 MAX_TOOL_ATTEMPTS 次收手。
/// 取消信号置位立即退出。事件通过 tool_tx 报回 UI。
///
/// tag 传 None = 本机还没装（检查时未检测到），版本号在作业内现查。
fn run_tool_update(
    idx: usize,
    mut tag: Option<String>,
    install_dir: PathBuf,
    progress_tx: std::sync::mpsc::Sender<(u64, u64)>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: std::sync::mpsc::Sender<(usize, ToolEvent)>,
    redraw_tx: std::sync::mpsc::SyncSender<()>,
) {
    let spec = &TOOL_SPECS[idx];
    let label = spec.label;
    // 消息出口：统一成「{label}: …」前缀，UI 直接显示在状态栏。
    let sink = |msg: &str| {
        let _ = tx.send((idx, ToolEvent::Status(format!("{label}: {msg}"))));
        let _ = redraw_tx.try_send(());
    };
    if install_dir.as_os_str().is_empty() {
        sink("没有可写入的安装目录，已放弃");
        return;
    }
    // 首次安装（pi 装进 <软件目录>\pi\）时目录还不存在，先建好。
    if let Err(e) = std::fs::create_dir_all(&install_dir) {
        sink(&format!("创建安装目录 {install_dir:?} 失败: {e}"));
        return;
    }
    let stage = install_dir.join(format!(".{}-update-stage", spec.id));
    // 上次若因「被占用」没装上，暂存里已留有解好的 exe：校验通过就别再重下
    // 60MB 压缩包，直接进替换（用户只需先关掉占用的进程再点一次按钮）。
    let reuse = find_exe_in_stage(&stage, spec.exe_name).is_some_and(|s| looks_like_exe(&s));
    // 下载层可能把探查来的错 tag 自愈成「真带产物」的那个，完成文案/版本号
    // 一律用 effective_tag，不能拿 tag 报。
    let mut effective_tag = String::new();
    let mut attempt = 1u32;
    loop {
        if cancel.load(Ordering::Relaxed) {
            sink("下载已取消");
            return;
        }
        // 重试封顶：网络类失败重试有意义（源会恢复），但「包结构不对」这类
        // 永久性失败每轮都要重下 60MB，无限重试纯属烧流量——到顶就收手。
        if attempt > MAX_TOOL_ATTEMPTS {
            sink(&format!(
                "连续 {MAX_TOOL_ATTEMPTS} 次未能完成更新，已停止重试；请检查网络后手动点按钮重试"
            ));
            return;
        }
        // 本轮网络策略：1=代理 2=直连 3+=镜像兜底（与自更新一致）。
        let (mode, prefer_mirror_now) = match attempt {
            1 => (detect_proxy_url().map(NetOverride::Proxy).unwrap_or(NetOverride::Direct), false),
            2 => (NetOverride::Direct, false),
            _ => (NetOverride::Direct, true),
        };
        let mode_label = if prefer_mirror_now { "镜像（直连兜底）".to_string() } else { net_mode_label_from(&mode) };
        set_net_override(mode);
        set_prefer_mirror(prefer_mirror_now);

        // 0) 本机没装过（tag 为空）→ 现在查最新版本号；与下载同属网络环节，
        //    同样按 3 秒节奏重试、共用 MAX_TOOL_ATTEMPTS 的封顶。
        if tag.is_none() {
            match fetch_latest_tag(spec.repo) {
                Ok(t) => {
                    sink(&format!("正在安装 {t}…"));
                    tag = Some(t);
                }
                Err(e) => {
                    let next_mode = retry_mode_label(attempt + 1);
                    sink(&format!(
                        "查询最新版本号未成功（第 {attempt}/{MAX_TOOL_ATTEMPTS} 次，网络: {mode_label}）: {e}，3 秒后切换 {next_mode} 重试…"
                    ));
                    if sleep_until_cancel(&cancel, retry_backoff(attempt)) {
                        sink("下载已取消");
                        return;
                    }
                    attempt += 1;
                    continue;
                }
            }
        }
        let tag = tag.as_deref().unwrap_or_default();
        // 1) 下载 zip（候选链逐个尝试，产物 looks_like_zip + 字节数对账）；复用
        //    暂存时跳过。
        let zip: Option<std::path::PathBuf> = if reuse {
            sink("复用上次已解压的文件，直接重试替换…");
            None
        } else {
            match download_tool_archive(spec, tag, &install_dir, &progress_tx, &cancel) {
                Ok((zip, _total, used_tag)) => {
                    effective_tag = used_tag;
                    Some(zip)
                }
                Err(e) => {
                    if cancel.load(Ordering::Relaxed) {
                        sink("下载已取消");
                        return;
                    }
                    if e.structural {
                        // 产物名/包结构不对：换源重下多少次都是同一个结果，
                        // 不烧那 5×60MB，直接收手并说清楚。
                        sink(&format!("下载中断：{}；不再自动重试", e.msg));
                        return;
                    }
                    let wait = retry_backoff(attempt);
                    let next_mode = retry_mode_label(attempt + 1);
                    sink(&format!(
                        "下载失败（第 {attempt}/{MAX_TOOL_ATTEMPTS} 次，网络: {mode_label}）: {}，{} 秒后切换 {next_mode} 重试…",
                        e.msg,
                        wait.as_secs()
                    ));
                    // 可中断等待：取消即刻生效；被取消就直接收手。
                    if sleep_until_cancel(&cancel, wait) {
                        sink("下载已取消");
                        return;
                    }
                    attempt += 1;
                    continue;
                }
            }
        };
        // 2) 解压到暂存目录（与安装目录同卷，后续 rename 才是原子替换）。
        let drop_zip = |z: &Option<std::path::PathBuf>| {
            if let Some(p) = z {
                let _ = std::fs::remove_file(p);
            }
        };
        if let Some(z) = &zip {
            sink("正在解压…");
            if let Err(e) = extract_zip(z, &stage) {
                drop_zip(&zip);
                let _ = std::fs::remove_dir_all(&stage);
                // 包已过 looks_like_zip 校验，tar 与 PS 却都解不开 → 包本身不对
                // （拼坏的/换了压缩算法），重下同一个包没有意义。
                sink(&format!("解压中断：{e}；不再自动重试"));
                return;
            }
        }
        // 3) 替换：备份旧 exe 为 .old（copy，运行中的映像也能读），再走
        //    install_update 的快路径/慢路径/回滚三段式。主 exe 可能裹在
        //    一层同名目录里（pi-windows-x64/pi.exe），故在暂存里找而不是死认
        //    stage/pi.exe。
        let Some(staged_exe) = find_exe_in_stage(&stage, spec.exe_name) else {
            let _ = std::fs::remove_dir_all(&stage);
            drop_zip(&zip);
            sink(&format!(
                "压缩包里找不到 {}（包结构与预期不符），已停止重试",
                spec.exe_name
            ));
            return;
        };
        // 套壳目录里的主 exe 装到安装目录后，其余文件也从那一层同步，
        // 否则会在安装目录里凭空多出一层同名目录。
        let sync_root = staged_exe.parent().unwrap_or(&stage).to_path_buf();
        let final_exe = install_dir.join(spec.exe_name);
        let old_exe = install_dir.join(format!("{}.old", spec.exe_name));
        // 首次安装（本机之前没有这个 exe）：没有 .old 可备份，完成文案也换一套。
        let first_install = !final_exe.is_file();
        // copy 目标已存在则直接覆盖（.old 始终保留最近一版旧程序），失败不阻断替换。
        // 提示语不能含「失败」字样：自更新 UI 按关键字复位 downloading 状态。
        if let Err(e) = std::fs::copy(&final_exe, &old_exe) {
            log_update(&format!("工具 {label} 备份 .old 失败: {e}"));
        }
        match install_update(&staged_exe, &final_exe, &old_exe, &sink) {
            InstallOutcome::Done => {
                // 4) 其余文件覆盖同步（pi 的 assets/native/theme/docs…）。
                if spec.sync_tree {
                    sink("正在同步程序文件…");
                    let fails = sync_tree(&sync_root, &install_dir, spec.exe_name);
                    if fails > 0 {
                        log_update(&format!("工具 {label} 同步 {fails} 个文件失败"));
                    }
                }
                // 5) 清理暂存（下载包已装完，不再需要续传）。
                let _ = std::fs::remove_dir_all(&stage);
                drop_zip(&zip);
                let done_tag = if effective_tag.is_empty() { tag } else { &effective_tag };
                log_update(&format!(
                    "工具 {label} 更新完成：{done_tag} → {final_exe:?}（旧版已备份 {old_exe:?}）"
                ));
                let _ = tx.send((
                    idx,
                    ToolEvent::Done {
                        msg: if first_install {
                            // 具体路径/是否已入启动命令由 UI 拼（它才知道配置改动
                            // 结果）；这里只给一句短消息。
                            format!("{label} {done_tag} 已安装")
                        } else {
                            format!("{label} 已更新到 {done_tag}，重新启动 {label} 即可生效")
                        },
                        // 直接采信装上去的 tag，不再去跑 `--version`：某些版本
                        // 改了输出格式抠不出数字，那样按钮会永远停在“有新版本”。
                        version: done_tag.trim_start_matches('v').to_string(),
                    },
                ));
                let _ = redraw_tx.try_send(());
                return;
            }
            InstallOutcome::Occupied => {
                // 目标被占用（{label} 正在本软件的内嵌终端里跑着、或被杀软持有）：
                // 保留解压暂存与下载包，下次点下载可直接重试替换（不再重下包）。
                // 必须让状态复位、按钮重新出现：否则「下载中」会一直卡住，
                // 用户点「✕ 取消」也无从下手（线程已退出），只能重启软件。
                sink(&format!(
                    "安装被占用：正式名 {final_exe:?} 一直被其他进程占用（多为本软件内正在运行的 {label} 会话或杀软扫描），已解好的文件保留在 {staged_exe:?}；关掉占用的 {label} 后再点一次下载即可，无需重新下载"
                ));
                let _ = tx.send((idx, ToolEvent::Finished));
                return;
            }
            InstallOutcome::BadDownload => {
                // 解压出的 exe 不合法：清掉暂存与压缩包残留。包已过 zip 校验、
                // 解压也成功，却拿不到合法 PE——同一个包重下多少次都一样
                // （镜像改写了内容 / 包里那版 exe 本身就是坏的），不重试。
                drop_zip(&zip);
                let _ = std::fs::remove_dir_all(&stage);
                sink("下载到损坏文件（压缩包里的 exe 不是有效程序），已停止重试");
                return;
            }
        }
    }
}

/// 点分数字版本比较（如 2025.06.30.0001），a > b 返回 true。
fn version_newer(a: &str, b: &str) -> bool {
    let pa: Vec<u64> = a.split('.').map(|s| s.parse().unwrap_or(0)).collect();
    let pb: Vec<u64> = b.split('.').map(|s| s.parse().unwrap_or(0)).collect();
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 本地版本的兜底值：`--version` 输出认不出（空）或认出来的比「我们亲手装的
/// 那个 tag」还旧时，用后者。
///
/// 为什么：pi / opencode 的 `--version` 格式会变，认不出时旧逻辑把空串当
/// “版本未知”→ 同一个 tag 被反复报成“有新版本”，用户刚点完下载，按钮又冒出
/// 来，看着像没装成功。装成功过就以装上的 tag 为准。纯函数，便于单测。
fn local_version_with_floor(parsed: &str, installed: Option<&str>) -> String {
    match installed {
        Some(v) if parsed.is_empty() || version_newer(v, parsed) => v.to_string(),
        _ => parsed.to_string(),
    }
}

/// 项目目录存在性（带 TTL 缓存）。每帧 UI 都要显示目录状态，直接 is_dir()
/// 是每帧每项目一次文件系统调用；2 秒内复用上次结果，过期才重新采样。
/// 独立成函数拿 cache 参数而非 &mut self：调用点在遍历 self.config 的
/// 循环里，避免借用冲突。
fn dir_exists(cache: &mut HashMap<String, (bool, Instant)>, path: &str) -> bool {
    const TTL: std::time::Duration = std::time::Duration::from_secs(2);
    let now = Instant::now();
    if let Some(&(ok, at)) = cache.get(path)
        && now.duration_since(at) < TTL
    {
        return ok;
    }
    let ok = Path::new(path).is_dir();
    cache.insert(path.to_string(), (ok, now));
    ok
}
/// 后台 spawn 完成的结果消息：(result, is_restore, saved_index)。
/// saved_index 仅恢复时有效（保存时的 dirs 索引），用于按原序插入页签。
type SpawnResult = (Result<Session, String>, bool, Option<usize>);

pub struct ClientApp {
    pub config: config::Config,
    pub tabs: Vec<Tab>,
    pub current: usize,
    /// 设置窗口（右下角「⚙ 设置」弹层）是否打开。
    ///
    /// **不默认打开**：启动一律收起（它不再是页签，也就不存在「上次停在设置页」
    /// 这回事）。关掉后 `current` 若正指着首页就留在首页，指着会话则回会话。
    pub settings_open: bool,
    /// 本帧刚由「⚙ 设置」按钮或状态栏更新提示打开：这一帧的点击就是「打开」本身，
    /// `settings_window` 不能把它当成「点窗外收起」（否则提示点开瞬间就被关掉）。
    settings_just_opened: bool,
    /// 设置窗口**本帧**左上角（窗口坐标，左上角原点）。
    ///
    /// 每帧由 `settings_win_pos` 现算：用户没拖过就贴右下角；拖过就用存下的
    /// 位置（再夹进窗口内，防止缩小窗口/换显示器后飘到看不见的地方）。
    settings_win_pos: egui::Pos2,
    pub screen: Screen,
    pub selected_project: usize,
    pub settings_command: String,
    pub settings_commands: Vec<String>,
    pub settings_new_command: String,
    /// 「判完成延迟」数字输入框的编辑缓冲：编辑期以它为准（每帧从配置重建会把
    /// 刚敲的字冲掉），失焦后回填配置里的夹紧值。
    done_quiet_edit: String,
    /// 「快捷键拦截」正在录入新组合（true = 录制中，等待用户按键）。
    key_recording: bool,
    /// 编辑命令时的索引和缓冲区（Some(i) = 内联编辑第 i 行）。
    pub settings_edit_idx: Option<usize>,
    pub settings_edit_buffer: String,
    /// 设置页里编辑的「工具更新目录」列表（工作副本，改动写回 config）。
    pub settings_tool_dirs: Vec<String>,
    /// 新增工具目录的输入框。
    pub settings_new_tool_dir: String,
    pub status: Option<String>,
    pub config_path: PathBuf,
    pub term_focused: bool,
    update_latest: Option<String>,
    check_tx: Sender<(String, Option<String>)>,
    update_rx: Receiver<(String, Option<String>)>,
    /// 下载进度：后台线程通过通道报告 (bytes_downloaded, total_bytes)。
    download_progress_rx: Option<Receiver<(u64, u64)>>,
    /// 自更新下载进度文本：画在设置页顶部更新横幅的「⬇ 下载中…」后面，
    /// 不占状态栏（同 ToolState::progress）。
    dl_progress: Option<String>,
    /// 当前正在下载更新（显示进度条，禁用下载按钮）。
    downloading: bool,
    /// 取消下载信号：用户点击取消时置 true，下载线程检测后退出。
    cancel_download: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 下载完成、新 exe 已替换，等待用户重启应用（显示重启按钮）。
    update_done: bool,
    /// 本次更新安装到的正式名 exe 路径：安装兜底可能把运行映像 rename 成 .old，
    /// 重启必须仍指向正式名（新版本），不能依赖 current_exe() 现算。
    update_final: Option<PathBuf>,
    /// pi / opencode 的更新状态（索引对应 TOOL_SPECS 顺序）。
    tools: Vec<ToolState>,
    /// 工具更新事件通道：(工具下标, 事件)。检查/下载/解压/替换全在后台线程。
    tool_tx: Sender<(usize, ToolEvent)>,
    tool_rx: Receiver<(usize, ToolEvent)>,
    /// 每个工具独立的下载取消信号（与自更新的 cancel_download 同构）。
    tool_cancel: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub input: Option<InputDialog>,
    pub confirm: Option<ConfirmDialog>,
    /// 用户已确认关闭应用（用于放行 close_requested）。
    close_confirmed: bool,
    redraw_tx: std::sync::mpsc::SyncSender<()>,
    /// 主题切换后的延迟全量重绘时刻：立即清缓存之外，等子进程重绘尘埃落定
    /// 后（约 100ms）再清一遍所有会话缓存并强制整帧，兜住晚到的脏状态。
    theme_settle_at: Option<std::time::Instant>,
    /// 页签拖动中记录的源索引；松手那帧消费掉并执行重排（None = 未在拖动）。
    drag_tab: Option<usize>,
    /// 项目列表拖动中记录的源索引；松手那帧消费掉并执行重排（None = 未在拖动）。
    drag_project: Option<usize>,
    /// 设置页命令列表拖动中记录的源索引；松手那帧消费掉并执行重排（None = 未在拖动）。
    drag_command: Option<usize>,
    /// 点击「启动」待 spawn 的会话（下一帧会话页签布局里按精确尺寸启动）。
    pending_launch: Vec<PendingLaunch>,
    /// 后台线程正在 spawn 的会话：(title, is_restore, relaunch_tab_index)。
    spawning: Vec<(String, bool, Option<usize>)>,
    /// 后台 spawn 完成的结果通道：(result, is_restore, saved_index)。
    /// saved_index 仅恢复时有效（保存时的 dirs 索引），用于按原序插入页签。
    spawn_rx: Option<Receiver<SpawnResult>>,
    /// 启动时待恢复的会话（同样推迟到首帧会话页签布局）。
    pending_restore: Vec<PendingLaunch>,
/// 恢复上次激活的页签（消费一次）。
    restore_active: Option<usize>,
    /// 会话页签区（首页/设置右侧那一段）的横向滚动偏移（px）。
    /// 只滚会话页签：首页与设置常驻左侧，页签过多时才需要滚。滚动**不画滚动条**。
    tab_scroll_x: f32,
    /// 是否仍把当前页签强制滚进视野。
    ///
    /// 只在「导航」时为真（点击切页 / Ctrl+Tab / 新建 / 关闭 / 恢复 / 拖动重排 /
    /// 改变窗口宽度）；滚轮拨过一次就置 false —— 用户正在自己看别的页签，每帧
    /// 强行把当前页签拽回来等于滚轮完全失效（页签条纹丝不动，看着就是「滚不动」）。
    tab_scroll_follow: bool,
    /// 上次开启跟随时记录的 `current`：靠「切页了吗」重新武装跟随，避开逐处
    /// 埋点（current 有十来处赋值，漏一处就表现为某个切页路径不跟随）。
    tab_scroll_follow_at: usize,
    /// 上一帧会话页签区的视口宽：窗口拉宽/缩小时重新跟随，否则当前页签可能被
    /// 挤出可视区（用户又没拨过滚轮，不会自己滚回来）。
    tab_scroll_view_w: f32,
    /// 启动恢复的会话按保存序暂存于此（save_i 槽位），全部完成后按序插入页签。
    /// 后台 spawn 完成顺序随机，逐条插入会因先到的高索引越界 panic，故先攒槽。
    restore_slots: Vec<Option<Result<Session, String>>>,
    /// 终端上次渲染的真实网格尺寸：重开崩溃页签/切启动命令时按它 spawn，
    /// 避免再走 80x24 → 首帧 resize 的错尺寸启动路径。
    last_term_size: (u16, u16),
    /// 原生窗口句柄：每帧轮询确保标题栏始终深色（防御 WM_SETTINGCHANGE 重置）。
    titlebar_hwnd: isize,
    /// 上一次实际生效的主题深浅：跟随系统时每帧对比，系统主题变化即重应用。
    last_theme_dark: bool,
    /// 主题切换后延迟补设黑色标题栏的时刻（等 winit 应用完帧尾的 SetTheme 命令）。
    titlebar_restore_at: Option<std::time::Instant>,
    /// 上次配置成功落盘时刻：窗口拖动/缩放变化时按它节流（见 CONFIG_SAVE_INTERVAL）。
    last_config_save: std::time::Instant,
    /// 上次发起更新检查的时刻：定期检查按设置页的间隔节流，
    /// 手动点「🔄 检查更新」也刷新它（免得刚点完 1 秒后定期检查又发一遍）。
    last_update_check: std::time::Instant,
    /// 「自动检查间隔」数字输入框的编辑缓冲：编辑期以它为准（每帧从配置重建会
    /// 把刚敲的字冲掉），失焦后回填配置里的夹紧值。
    update_interval_edit: String,
    /// 连续落盘失败标记：每个失败区间只在状态栏提示一次，避免反复刷屏。
    config_save_failed: bool,
    /// 终端会话用 egui 上下文做 OSC 52 剪贴板写入并传给后台解析线程。
    ctx: egui::Context,

    /// 项目目录存在性缓存：path → (是否存在, 采样时间)。首页列表与详情页
    /// 每帧都要画"目录存在/不存在"，直接 is_dir() 是每帧每项目一次磁盘
    /// 调用（网络盘上明显拖帧），TTL 内复用结果。
    dir_exists_cache: HashMap<String, (bool, Instant)>,
/// 页签标题排版宽度缓存：title → 宽度。标题几乎不变，避免每页签每帧
    /// 一次全量 layout_no_wrap 测宽。
    title_width_cache: HashMap<String, f32>,
    /// 页签图标槽 / 关闭按钮的固定宽度（🔄 与 × 全进程一样），字体变了才重算。
    tab_metrics: Option<(egui::FontId, f32, f32)>,
    /// pi 模型配置（编辑态）。
    pi_models: config::ModelsConfig,
    /// oh-my-pi 模型配置（编辑态）。
    omp_models: config::ModelsConfig,
    /// opencode 供应商配置（编辑态；与 pi/omp 的 schema 不同，单列一套）。
    opencode_models: config::OcProviders,
    /// opencode 配置读取失败的原因（如 jsonc 里写了注释）。非空时设置页只
    /// 提示、不提供编辑与写回：宁可让人手改，也不能洗掉原文件。
    opencode_load_err: Option<String>,
    /// opencode 顶层 `model`（默认模型，程序不修改，仅展示）。
    opencode_default_model: String,
    /// 连续拦截到的 panic 次数（UI 帧 / 逻辑帧各计一份）。
    /// 连续多帧 panic = 那段代码每帧都崩：此时不再主动重绘
    /// （否则日志被浸浸、CPU 空转），等用户交互再重试。
    panic_streak_ui: u32,
    panic_streak_logic: u32,
    /// 模型设置当前页签：0=pi，1=oh-my-pi，2=opencode。
    model_settings_tab: usize,
    /// 设置页当前展开的那一块（手风琴）：None = 全收起。它是互斥的**唯一真相**，
    /// 每次渲染都用它去强制各块的开合（`settings_section`），并持久化在 egui data 里
    /// （重启后还是上次那块开着）。
    open_settings_sec: Option<&'static str>,
    /// 是否已从 egui data 读过一次 `open_settings_sec`（避免每次进设置页都重读，
    /// 把用户刚点开的块拉回旧值）。
    settings_sec_loaded: bool,
    /// 供应商名编辑缓冲（页签, 当前键, 输入缓冲）：失焦前不重命名、不落盘。
    provider_name_edit: Option<(usize, String, String)>,
    /// 模型 context/max 数字编辑缓冲（页签, 供应商键, 模型行号, context, max）：
    /// 失焦前不写回，避免清空后重打拼接出错误数值。
    model_num_edit: Option<(usize, String, usize, String, String)>,
    /// 后台重绘跳帧计数器：后台页签收到 redraw 信号时累计，达到跳帧阈值才真正重绘。
    bg_frame: u64,
/// 首页项目列表搜索过滤文本。
    search_query: String,
    /// 待异步重新启动/切换命令的页签。
    pending_relaunch: Vec<PendingRelaunch>,
    /// 本帧的滚轮输入（raw_input_hook 统计原始事件，见 terminal::Wheel）。
    /// 跨帧不保留：指针不在终端上就该丢弃，否则会攒成延迟滚动。
    wheel: terminal::Wheel,
    /// 本帧滚轮是否发生在原生标题栏上（egui 此时指针为 PointerGone）。
    title_wheel_hit: bool,

}


/// 「用户此刻正盯着这个页签」（纯函数，便于单测）。**只管通知，不管图标**。
///
/// 必须是**当前页签**且**应用在前台**两个条件同时成立。为什么不能只看「当前页签」：
/// Alt-Tab 出去 / 点别的程序 / 本窗口被别的窗口盖住时，人根本不在屏幕前那个页签上。
/// 有了它，「正在被盯着」这一种情况才不弹**系统通知**（打断式）。
///
/// 注意它**不参与** ✅ 图标判定（图标看 `has_been_viewed`，见 [`tab_icon`]）：
/// 当前（激活）页签跑完同样先亮 ✅，`watched` 只管系统通知的计时豁免。
fn watched(is_current: bool, app_fg: bool) -> bool {
    is_current && app_fg
}

/// 页签状态图标（纯函数；参数与 [`Session`] 的屏幕时间戳一一对应，便于逐项钉住）。
///
/// 仅作**兜底判据**：子程序自报 OSC 7501 时由 session_icon_code 优先采信；
/// 从未上报才走这里的屏幕可见格对比（纯画面对比），不按 agent 分家、不追 JSONL/DB：
/// reader 逐块把可见格字符与上次快照比对，`last_change` = 最近一次**任何一个格**
/// 变了的时刻（`last_screen_change_ms` / `last_content_ms` 取最新）。
///
/// 为什么不用「收到字节 / 转义占比」：全屏 TUI 每帧把整屏同样的字重画一遍，
/// 字节一直来、转义占比也判不准，于是「静止画面」被判成「一直在跑」→ 🔄 常驻、
/// ✅ 永远亮不出来。屏幕上没变，就是没在跑——唯一无法伪造的信号。
///
/// 判定链（自上而下，先到先得）：
/// ❌ 进程已退出 / 🔄 启动加载中 → 压过一切。
/// 🔄 屏幕上**任何**变化距今 < DONE_QUIET_MS（含进度条那种一跳只改 1~3 格的）。
/// ✅ 有内容、**未查看**、且已过上述静默门槛 → 完成/待查看。
/// 其余（已查看 / 从无内容）→ 空。激活页签跑完同样先亮 ✅（不看是不是当前页签），
/// 切到别的页签（记账在 `has_been_viewed`）就熄。
///
/// 判据**只看终端输出**：用户打字/滚轮引发的回显与真输出同一条路，没有
/// 「用户驱动例外」。旧例外两头出错：打字回显只改 1~2 格（不刷内容时间戳）→
/// 直接掉进 ✅；滚动转发整屏重绘 → 例外把 🔄 吞掉后剩余条件不成立 → 图标空掉。
fn tab_icon(
    exited: bool,
    loading: bool,
    count: u32,
    viewed: bool,
    last_change: u64,
    now_ms: u64,
    done_quiet_ms: u64,
) -> Option<&'static str> {
    if exited {
        return Some("❌");
    }
    if loading {
        return Some("🔄");
    }
    // 静默门槛（done_quiet_ms）看**屏幕上任何一次变化**：`git pull` 的
    // `Receiving objects: 12% (1/8)` 每跳只改 1~3 格，只认成规模内容就会在 ✅
    // 亮着的同时让进度照爬（用户反馈「页签需要忠实显示实际状态」）。
    // last_change=0（从未变过）时不算新鲜，零输出会话不参与完成判定。
    if last_change != 0 && now_ms.saturating_sub(last_change) < done_quiet_ms {
        return Some("🔄");
    }
    if count > 0 && !viewed && last_change != 0 {
        return Some("✅");
    }
    // 空：无内容可看 / 已查看过。
    None
}

/// [`tab_icon`] 的图标码（存进 Session.state_icon 的低 2 位）。
const ICON_EMPTY: u8 = 0;
/// ✅ 完成/待查看。
const ICON_DONE: u8 = 1;
/// 🔄 运行中（或加载中，渲染层直接给 🔄）。
const ICON_BUSY: u8 = 2;
/// ❌ 已退出（渲染层直接给 ❌，不进快照）。
const ICON_ERR: u8 = 3;
/// ❓ OSC 7501 自报 blocked（等权限/回答）。
const ICON_BLOCKED: u8 = 4;
/// ⚠ OSC 7501 自报 error（进程还活着，区别 ❌ 已退出）。
const ICON_WARN: u8 = 5;
/// state_icon 的位：判定那一刻进程是否已退出。
const SNAP_EXITED: u8 = 0b1000;
/// state_icon 的位：判定那一刻是否加载中。
const SNAP_LOADING: u8 = 0b10000;

fn icon_code(icon: Option<&'static str>) -> u8 {
    match icon {
        None => ICON_EMPTY,
        Some("✅") => ICON_DONE,
        Some("🔄") => ICON_BUSY,
        Some("❌") => ICON_ERR,
        Some(_) => ICON_EMPTY,
    }
}

fn icon_from_code(code: u8) -> Option<&'static str> {
    match code {
        ICON_DONE => Some("✅"),
        ICON_BUSY => Some("🔄"),
        ICON_ERR => Some("❌"),
        ICON_BLOCKED => Some("❓"),
        ICON_WARN => Some("⚠"),
        _ => None,
    }
}

/// OSC 7501 自报状态 → 图标码（idle = 空，无事可做）。
fn prog_icon_code(state: u8) -> u8 {
    match state {
        crate::session::PROG_IDLE => ICON_EMPTY,
        crate::session::PROG_WORKING => ICON_BUSY,
        crate::session::PROG_DONE => ICON_DONE,
        crate::session::PROG_BLOCKED => ICON_BLOCKED,
        crate::session::PROG_ERROR => ICON_WARN,
        _ => ICON_EMPTY,
    }
}

/// 图标码的统一判据：退出/加载压过一切，其次 OSC 7501 自报，最后屏幕启发式。
fn icon_code_with_prog(prog: u8, exited: bool, loading: bool, heuristic: u8) -> u8 {
    if exited {
        ICON_ERR
    } else if loading {
        ICON_BUSY
    } else if prog != 0 {
        // ponytail: 自报后长期采信（同一 PTY 换程序后可能陈旧）→ 升级路径：前台进程变更时清 prog_state。
        prog_icon_code(prog)
    } else {
        heuristic
    }
}

/// 两条消费路径（1s 快照 / 每帧渲染）共用的取码入口，避免再次各判各的。
fn session_icon_code(
    s: &crate::session::Session,
    viewed: bool,
    now_ms: u64,
    done_quiet_ms: u64,
) -> u8 {
    let prog = s.prog_state.load(Ordering::Relaxed);
    let heuristic = icon_code(tab_icon(
        false,
        false,
        s.output_count.load(Ordering::Relaxed),
        viewed,
        s.last_activity_ms(),
        now_ms,
        done_quiet_ms,
    ));
    icon_code_with_prog(prog, s.exited.load(Ordering::Acquire), s.loading_active(now_ms), heuristic)
}

/// 「现在该不该重算状态快照」（纯函数，把频率语义钉在测试里）。
///
/// 默认走 [`STATE_CHECK_MS`] 门限（最快 1s 一次）；三条**事件驱动**的例外立即
/// 放行，否则会迟钝到能看出来：① 首次（`last_check == 0`）；② 退出/加载态与
/// 快照里的位不一致（❌ 与启动 🔄 不能等下一秒）；③ 屏幕刚变过（命令刚跑起来
/// 🔄 要立刻亮）。放行量可控：reader 侧时间戳每有可见格变化才推一次。
fn state_due(
    last_check_ms: u64,
    now_ms: u64,
    last_change_ms: u64,
    snap: u8,
    exited: bool,
    loading: bool,
) -> bool {
    if last_check_ms == 0 || now_ms.saturating_sub(last_check_ms) >= STATE_CHECK_MS {
        return true;
    }
    if (snap & SNAP_EXITED != 0) != exited || (snap & SNAP_LOADING != 0) != loading {
        return true;
    }
    last_change_ms > last_check_ms
}

/// App 侧的快照刷新：把图标 + 完成态**一起**算进 Session 的原子里。
///
/// 页签图标（tab_bar）与「任务完成」通知（update_done_states）都只读这份快照，
/// 1s 门限也只在这里生效一次——两个消费者因此永远不会互相矛盾。
fn refresh_tab_state(s: &crate::session::Session, now_ms: u64, done_quiet_ms: u64) {
    let last_check = s.state_check_ms.load(Ordering::Relaxed);
    let snap = s.state_icon.load(Ordering::Relaxed);
    let exited = s.exited.load(Ordering::Acquire);
    let loading = s.loading_active(now_ms);
    let prog = s.prog_state.load(Ordering::Relaxed);
    // 状态只看最近一次屏幕活动（任意可见格变化，含单格动画/进度）。
    let last_change = s.last_activity_ms();
    // OSC 7501 是程序自报的可靠信号：不走扫描/刷新的 1s 门限，也不吃「判完成延迟」
    // （done_quiet_ms 只对屏幕启发式生效）。状态变化立刻反映。
    if prog == 0 {
        if !state_due(last_check, now_ms, last_change, snap, exited, loading) {
            return;
        }
    } else {
        let want = icon_code_with_prog(prog, exited, loading, ICON_EMPTY);
        let flags = ((exited as u8) * SNAP_EXITED) | ((loading as u8) * SNAP_LOADING);
        if snap == (want | flags) && last_check != 0 {
            return;
        }
    }
    s.state_check_ms.store(now_ms, Ordering::Relaxed);
    let code = session_icon_code(s, s.has_been_viewed.load(Ordering::Relaxed), now_ms, done_quiet_ms);
    let flags = ((exited as u8) * SNAP_EXITED) | ((loading as u8) * SNAP_LOADING);
    s.state_icon.store(code | flags, Ordering::Relaxed);
// 完成态与图标同源同刻、同一份判据：只有「会亮 ✅」的快照才允许进入
    // 「任务完成」通知分支——退出/加载中不算、画面高频动不算、成规模内容
    // 静默 ≥3s 且未查看才算。通知那侧另有
    // out_bytes / viewed / 10s 静默等门槛（见 update_done_states）。
    s.state_done.store(code == ICON_DONE, Ordering::Relaxed);
}

/// 读快照出图标，再用**当前实际状态**纠正两条：
/// ① 退出/加载中即时纠正（事件驱动，不受 1s 门限约束）；
/// ② 已查看则把 ✅ **立刻**抹掉（每帧直读 viewed，不等 1s 快照门限）——
///   用户刚操作过就不该还挂着「待查看」；
/// ③ 「在跑 / 不在跑」按**此刻**的屏幕时间戳重判（[`live_icon_code`]）：
///   快照是 1s 才重算一份的采样，屏幕在采样之后刚变过 → 快照还写着「空」而画面
///   明明在动；反之屏幕已经停够门槛 → 快照还挂着 🔄。图标是给人看的，这两条
///   迟滞一眼就能看见，所以渲染路径每帧按实时值纠正。
///
/// ✅ 会不会被这里“提前”点亮：不会。实时值走的是与快照**同一套判据**
/// （`live_icon_code` 直接调 `tab_icon`），所以「停够门槛 → ✅」这一条两边算出来
/// 必然一样，只是实时这边不用等下一个 1s 采样点。真正被改变的是两个方向上的
/// 半拍迟滞：采样之后屏幕又变过（空 → 🔄）、采样之后又停够门槛（🔄 → ✅/空）。
/// 「已查看」把 ✅ 抹成空这一条照旧（每帧直读 viewed）。
fn tab_icon_from_snap(
    s: &crate::session::Session,
    viewed: bool,
    now_ms: u64,
    done_quiet_ms: u64,
) -> Option<&'static str> {
    // 直接按当前真实状态算，不再经 1s 采样快照中转：采样/快照的迟滞本身就是
    // 「页签状态跟实际不一致」的来源。通知侧仍走 refresh_tab_state：启发式 1s 门限 /
    // OSC 7501 自报立即生效（不吃 done_quiet_ms）。
    let code = session_icon_code(s, viewed, now_ms, done_quiet_ms);
    if viewed && code == ICON_DONE {
        return None;
    }
    icon_from_code(code)
}

/// Tab 的轻量投影（Tab 持有 Session，坐标换算只需这四类）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum TabKind {
    Home,
    /// 未退出的会话：会持久化并恢复。
    Alive,
    /// 已退出的会话 / 重启占位：不恢复，坐标中不占位。
    Gone,
}

/// 计算持久化的 (active, settings_pos)，坐标系 = 恢复后的页签数组：
/// [Home] + 存活会话，已退出页签不恢复。最后 current = active（见 ui()
/// 恢复流程）。直接存 self.current（满页签索引）会整体左移错位（active 落到
/// 隔壁页签），故必须先滤掉已退出的。
///
/// settings_pos **已无意义**（设置不再是页签，见 `Tab` 的说明），恒回 0，只为
/// 兼容 config::TabsState 里那个保留字段；返回值保留成元组是为了不动
/// current_tabs_state 的调用形状。
fn restore_coords(kinds: &[TabKind], current: usize) -> (usize, usize) {
    let mut pre = 1usize; // 下一个「插入前」槽位（1 = Home 之后）
    let mut active = 0usize; // 0 = Home / 无匹配
    for (i, k) in kinds.iter().enumerate() {
        if i == current && *k != TabKind::Home {
            active = pre;
        }
        if *k == TabKind::Alive {
            pre += 1;
        }
    }
    (active, 0)
}

/// 设置窗口（右下角「⚙ 设置」浮层）的尺寸。
///
/// 定宽 + 定高：设置页里全是表格/输入框/滑杆，宽度一随内容变，行内控件就会
/// 跳动（滑杆会把整页撑宽，缩回来时输入框又换行）。高度用满内容区再减按钮带，
/// 超出部分由内部 ScrollArea 滚——见 settings_window。
struct SettingsWinSpec {
    w: f32,
    h: f32,
}
const SETTINGS_WIN: SettingsWinSpec = SettingsWinSpec { w: 720.0, h: 560.0 };

/// 设置窗口默认位置与内容区右下角之间的留白。按钮已经贴死右下角，窗口仍
/// 让开一圈，免得边框顶到内容区边缘。
const SETTINGS_WIN_MARGIN: f32 = 10.0;

/// 页签栏里页签内外的固定空隙（绘制与滚动量算共用一份数字，避免两处漂移）。
const TAB_GAP: f32 = 4.0;

/// 页签上的关闭按钮字形。
///
/// ×（U+00D7）：一行字大小的细线叉，跟标题同一套字体，跟「关闭」的语感最贴。
/// 曾经换成 ❌（U+274C）图色块醒目，但 emoji 自带彩底、比正文粗一圈，压在页签
/// 里显眼得像另一个控件，用户要求改回 ×——命中率靠下面的放大命中区（
/// CLOSE_HIT_PAD_X/Y）与左侧那格空格保障，不靠字形。
const CLOSE_GLYPH: &str = "×";

/// 标题与 × 之间固定垫的宽度（一个空格的观感）。
///
/// 它同时是「× 不贴着标题最后一个字」的间距与「关闭命中区左半边」的延伸：
/// 贴着时想点关闭会点到标题（=切页）、想点标题会误关，两头都不舒服。
const CLOSE_GAP: f32 = 4.0;

/// × 命中矩形在字形之外左右各外扩的宽度。
///
/// 命中率全靠它：× 只占几个像素宽，用鼠标尖去戳一个 14px 高的细叉，手一抖就落到
/// 页签上变成切页。外扩到「字形 + 左右各 4px + 左边那一格空格」≈ 两倍宽。
const CLOSE_HIT_PAD_X: f32 = 4.0;

/// × 命中矩形上下外扩的高度：撑满整个行高（页签只有一行，于是整块右端都能点）。
const CLOSE_HIT_PAD_Y: f32 = 5.0;

/// 页签区视口两端滚动按钮的槽宽（见 strip_scroll_btn / strip_btn_reserve）。
///
/// 按钮**占布局位**，不叠在页签上：两端各留这么宽，页签视口相应变窄，页签正文
/// 一个字都不会被盖住（旧实现拿 16px 渐变底衬压在视口边缘，正好把被切掉半截的
/// 页签吃掉）。18px ≈ 一个 14px 字形加左右留白，够当热区也不抢地方。
const TAB_SCROLL_BTN_W: f32 = 18.0;

/// 会话页签视口的宽度下界：窄到这个数以内就不预留滚动按钮了（见
/// strip_btn_reserve）——按钮的职责是**不让页签被遮挡**，反过来把仅剩的页签挤
/// 没了就本末倒置，这时只剩滚轮。
const TAB_SCROLL_MIN_STRIP_W: f32 = 48.0;

/// 一行页签的横向度量（绘制公式与滚动量算共用）。
#[derive(Clone, Copy)]
struct StripMetrics {
    /// 状态图标槽宽（所有页签相同）。
    slot_w: f32,
    /// 「×」宽（占位页签没有 ×）。
    close_w: f32,
    /// 页签最小内容宽（≈四个汉字）。
    min_width: f32,
    /// 页签**之间**的间距：绘制的 add_space(TAB_GAP) + 父布局 item_spacing.x。
    gap: f32,
    /// 页签 Frame 的左右内边距之和。
    pad: f32,
}

/// 会话页签区的排布结果：每个下标在内容坐标系里的 `[x, x+w]`，以及内容总宽。
struct StripGeom {
    spans: Vec<(usize, f32, f32)>,
    content_w: f32,
}

/// 纯计算：把一行页签排成 `[x, x+w]`（相对内容左缘）。`items` = (下标, 标题宽, 有无 ×)。
///
/// 必须与绘制里 Frame 内的排版一致——差几像素只会让滚动范围略偏，不会错位
/// （真正的定位一直由 egui 布局负责，这里只用来算裁剪范围与跟随位置）。
fn strip_geom(items: &[(usize, f32, bool)], m: StripMetrics) -> StripGeom {
    let mut spans = Vec::with_capacity(items.len());
    let mut x = 0.0f32;
    for &(i, title_w, has_close) in items {
        if !spans.is_empty() {
            x += m.gap;
        }
let inner = m.slot_w + TAB_GAP + title_w
            + if has_close { TAB_GAP + m.close_w } else { 0.0 };
        // 占位页签（无 ×）的补白公式比会话页签少减一个间距，最小宽度也跟着少一个
        // —— 否则滚动范围会比实际画出来的宽，末尾多出一截空白。
        let min_w = m.min_width - if has_close { 0.0 } else { TAB_GAP };
        let w = inner.max(min_w) + m.pad;
        spans.push((i, x, w));
        x += w;
    }
    StripGeom { spans, content_w: x }
}

/// 把 `[x, x+w]` 挪进视口：整体可见就不动；左出界贴左、右出界贴右。
///
/// 单个页签比视口还宽时只能贴左（两端都露不全，贴左保前缀可见）。
fn offset_to_show(off: f32, view_w: f32, content_w: f32, x: f32, w: f32) -> f32 {
    let max_off = (content_w - view_w).max(0.0);
    let off = off.clamp(0.0, max_off);
    if w >= view_w {
        return 0.0;
    }
    let shown = if x < off {
        x
    } else if x + w > off + view_w {
        x + w - view_w
    } else {
        off
    };
    shown.clamp(0.0, max_off)
}

/// 会话页签区横向偏移的**单帧决策**（纯函数，滚动行为全在这）：
/// 返回 `(新偏移, 新的 follow)`。
///
/// `follow` = 是否仍把当前页签抢回视野。两边都能关：
///  - 本帧拨了轮（`wheel != 0`）→ 置 false。用户正在自己看别的页签，每帧拿
///    当前页签跑一遍 `offset_to_show` 就等于**拨一下就被抅回去**：当前页签正是
///    左边那个时偏移恒为 0，滚轮彻底失灵（这就是「页签滚不动」的成因）。
///  - 切页 / 改窗口宽度时由调用方重新置 true（此时用户要的是「跳到那一页」）。
///
/// `active_span` = 当前页签在内容坐标系里的 `[x, w]`（不在会话区则 None）。
fn strip_offset(
    off: f32,
    wheel: f32,
    follow: bool,
    view_w: f32,
    content_w: f32,
    active_span: Option<(f32, f32)>,
) -> (f32, bool) {
    let max_off = (content_w - view_w).max(0.0);
    let mut off = off.clamp(0.0, max_off);
    let mut follow = follow;
    if wheel != 0.0 {
        off = (off - wheel).clamp(0.0, max_off);
        follow = false;
    }
    if follow && let Some((x, w)) = active_span {
        off = offset_to_show(off, view_w, content_w, x, w);
    }
    (off, follow)
}

/// 会话页签区视口两端的滚动箭头显隐（纯函数，测试照抄这份）：`(左, 右)`。
///
/// 内容不比视口宽（压根没得滚）时两端都不出箭头；贴到一端时那一端也收起来——
/// 留 0.5px 容差吃掉浮点残差，否则 `off` 与 `max_off` 差最后 1e-4 像素也会被判成
/// 「还能往回滚」，箭头就在到头后赖着不走。
/// 会话页签区视口两端的滚动**按钮**是否可点（纯函数，测试照抄这份）：`(左, 右)`。
///
/// 内容不比视口宽（压根没得滚）时两端都不可点；贴到一端时那一端也收起来——
/// 留 0.5px 容差吃掉浮点残差，否则 `off` 与 `max_off` 差最后 1e-4 像素也会被判成
/// 「还能往回滚」，按钮到头后还能点却不动。
///
/// 与 [`strip_btn_reserve`] 的分工：本函数管**能不能点**，那边管**占不占位**。
/// 占位一旦出现就固定，到头的那一端只是画成灰的。
fn strip_arrows(off: f32, view_w: f32, content_w: f32) -> (bool, bool) {
    let max_off = (content_w - view_w).max(0.0);
    if max_off <= 0.5 {
        return (false, false);
    }
    (off > 0.5, off < max_off - 0.5)
}

/// 点按钮后的目标偏移（纯函数）：走「大半屏」一步，一步迈到头就直接贴到那一端，
/// 免得大页签时连点几次还在半路磨。
fn strip_arrow_scroll(off: f32, view_w: f32, content_w: f32, left: bool) -> f32 {
    let max_off = (content_w - view_w).max(0.0);
    let step = (view_w * 0.6).clamp(48.0, 220.0);
    (if left { off - step } else { off + step }).clamp(0.0, max_off)
}

/// 会话页签区是否要给两端**预留滚动按钮位**，返回该预留的总宽（纯函数，
/// 测试照抄这份）。0 = 不预留（视口就是全部可用宽）。
///
/// 判据：`content_w > view_w - 两端按钮总宽`，即「扣掉按钮后仍然放不下」。用
/// 这个而不是「`content_w > view_w`」：后者会在内容量刚好卡在两端按钮之间时预留
/// 出两个永远点不动的死按钮（内容已经装得下了）。
///
/// 视口窄到连按钮位本身都摆不下时返回 0（不预留）：宁可只剩滚轮，也不能让按钮把
/// 页签挤没了——按钮的职责是**不让页签被遮挡**，反过来把页签挤掉就本末倒置。
fn strip_btn_reserve(view_w: f32, content_w: f32) -> f32 {
    let two = TAB_SCROLL_BTN_W * 2.0;
    if view_w < TAB_SCROLL_MIN_STRIP_W + two {
        return 0.0;
    }
    if content_w > view_w - two {
        two
    } else {
        0.0
    }
}

/// 页签区视口一端的滚动**按钮**。`left` = 画左端那一支。返回是否被点击
/// （点击 = 翻半屏）。
///
/// 关键区别：**它不叠在页签上**。槽位是布局位（见 [`strip_btn_reserve`]），页签
/// 视口从按钮右侧开始，页签正文一个字都不会被盖住——旧实现拿 16px 渐变底衬压在
/// 视口边缘，被切掉半截的页签正好被底衬吃掉，等于拿「遮住」换「不跳动」。
///
/// 底衬只在悬停时画（透明 → widgets.hovered.bg_fill）：平时页签栏是平的，按钮
/// 不抢视觉权重；鼠标移上去才亮起来，加上 PointingHand 光标——可点这事儿得看得见
/// 摸得着，不然它就只是个装饰。禁用态（已经到头）连底都不画，只把字形调淡到
/// 一眼看出点不动。
fn strip_scroll_btn(ui: &egui::Ui, rect: egui::Rect, left: bool, enabled: bool) -> bool {
    let hovered = enabled && ui.rect_contains_pointer(rect);
    if hovered {
        ui.painter()
            .rect_filled(rect, 4.0, ui.visuals().widgets.hovered.bg_fill);
    }
    let color = if !enabled {
        // 到头的一端：仍占位（页签不跳），但明显不可点。
        ui.visuals().weak_text_color().gamma_multiply(0.35)
    } else if hovered {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    // 用字形（◀ ▶）而不是两条线段画 chevron：setup_fonts 已把 seguiemj.ttf
    // （Segoe UI Emoji）/ seguisym.ttf（Segoe UI Symbol）挂成**逐字形**兜底，
    // 实探（tests 里按字体图集像素验过，UV 矩形里是完整实心三角形）U+25C0 /
    // U+25B6 在这里有字形。走字体就不用自己调笔画粗细/颜色，悬停、禁用、深浅
    // 主题全都自动跟着走。
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        if left { "◀" } else { "▶" },
        egui::TextStyle::Body.resolve(ui.style()),
        color,
    );
    // 交互：整个槽位都是热区；只认指针点击（键盘 Enter/Space 不该翻页，
    // 与页签本身同一套口径，见 tab_focus.rs）。
    let resp = ui.interact(
        rect,
        egui::Id::new(("tab_strip_scroll_btn", left)),
        egui::Sense::click(),
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    enabled && resp.clicked_by(egui::PointerButton::Primary)
}

/// 通知侧额外的静默门槛（纯函数，便于单测）：只在 ✅ 之外再要求一段更长的
/// 无内容变化，见 [`TOAST_QUIET_MS`] 的理由（agent 回合中途静默 ≠ 回合结束）。
/// 从未有内容（时间戳仍是初始 0）的会话直接否决——那是「压根没输出」。
fn toast_quiet_enough(last_content_ms: u64, now_ms: u64) -> bool {
    last_content_ms != 0 && now_ms.saturating_sub(last_content_ms) > TOAST_QUIET_MS
}

/// 同页签 10s 一条的通知节流（TOAST_MIN_INTERVAL_MS）。通过即占位时间戳——
/// 后续被「用户正盯着」「启动宽限」「已通知」分支静默吞掉也照占，宁可少弹。
fn allow_toast(s: &Session, now_ms: u64) -> bool {
    let last = s.last_toast_ms.load(Ordering::Relaxed);
    let allowed = last == 0 || now_ms.saturating_sub(last) >= TOAST_MIN_INTERVAL_MS;
    if allowed {
        s.last_toast_ms.store(now_ms, Ordering::Relaxed);
    }
    allowed
}

impl ClientApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_fonts(&cc.egui_ctx);
        // 移除 egui 默认的 Ctrl+Q（Cmd-Q）退出快捷键：它在首页等无消费控件处
        // 会发送 ViewportCommand::Close 关闭整个应用。清空后仅剩系统级关闭
        // （标题栏 × / Alt+F4），终端页签内 Ctrl+Q 仍照常转发给子进程（0x11）。
        cc.egui_ctx
            .options_mut(|o| o.quit_shortcuts.clear());
        let mut config = config::load();
        // 启动时把「本软件同级目录下的 pi / opencode」写进默认配置（路径由
        // current_exe 推得，各机器自用、不写死）；补了内容就顺手落盘一次。
        if fill_default_tool_paths(&mut config) {
            let _ = config::save(&config);
        }
        let initial_dark = config.settings.dark_mode;
        apply_theme(
            &cc.egui_ctx,
            if config.settings.follow_system {
                #[cfg(target_os = "windows")]
                { query_windows_dark_mode() }
                #[cfg(not(target_os = "windows"))]
                { matches!(cc.egui_ctx.system_theme(), None | Some(egui::Theme::Dark)) }
            } else {
                config.settings.dark_mode
            },
        );
        let titlebar_hwnd = hwnd_of(cc);
        // 手动设一次保证首帧即黑。再发一次 SetTheme(Dark)：winit 0.30 的 set_theme
        // 不更新内部 preferred_theme（build 时为 None），WM_SETTINGCHANGE 时它会把
        // 窗口重应用为系统默认浅色——真正的兜底在 logic() 每帧轮询补设（见下）。
        set_titlebar_theme(titlebar_hwnd);
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
        let config_path = config::config_path();
        let settings_command = config.settings.tui_command.clone();
        let settings_commands = config.settings.tui_commands.clone();
        let settings_tool_dirs = config.settings.tool_paths.clone();
        // opencode 配置：读失败（如 jsonc 带注释）时只记错、设置页不提供写回。
        let (opencode_models, opencode_load_err) = match config::load_opencode_providers() {
            Ok(c) => (c, None),
            Err(e) => (config::OcProviders::default(), Some(e)),
        };
        let opencode_default_model = config::opencode_default_model();
        // 恒定帧率渲染，无需唤醒通道；保留 sender 供历史代码 try_send（无 receiver 时直接报错，不阻塞）。
        let redraw_tx = std::sync::mpsc::sync_channel(1).0;
        let ctx = cc.egui_ctx.clone();
        let (check_tx, update_rx) = std::sync::mpsc::channel();
        let (tool_tx, tool_rx) = std::sync::mpsc::channel();
        let saved_tabs = config.tabs.clone();
        let saved_active = config.tabs.active;
        let mut app = Self {
            config,
            // 设置不再是页签：页签数组里只有首页 + 会话，设置是右下角按钮 +
            // 浮层窗口（见 settings_button / settings_window），启动时收起。
            tabs: vec![Tab::Home],
            current: 0,
            settings_open: false,
            settings_just_opened: false,
            settings_win_pos: egui::Pos2::ZERO,
            screen: Screen::Main,
            selected_project: 0,
            settings_command,
            settings_commands,
            settings_new_command: String::new(),
            done_quiet_edit: String::new(),
            key_recording: false,
            settings_edit_idx: None,
            settings_edit_buffer: String::new(),
            settings_tool_dirs,
            settings_new_tool_dir: String::new(),
            status: None,
            config_path,
            term_focused: false,
            update_latest: None,
            download_progress_rx: None,
            dl_progress: None,
            downloading: false,
            cancel_download: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            update_done: false,
            update_final: None,
            tools: (0..TOOL_SPECS.len()).map(|_| ToolState::new()).collect(),
            tool_cancel: (0..TOOL_SPECS.len())
                .map(|_| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
                .collect(),
            input: None,
            confirm: None,
            close_confirmed: false,
            check_tx,
            update_rx,
            tool_tx,
            tool_rx,
            redraw_tx,
            theme_settle_at: None,
            drag_tab: None,
            drag_project: None,
            drag_command: None,
            pending_launch: Vec::new(),
            restore_slots: Vec::new(),
            pending_restore: Vec::new(),
            spawning: Vec::new(),
            spawn_rx: None,
restore_active: None,
        tab_scroll_x: 0.0,
        tab_scroll_follow: true,
        tab_scroll_follow_at: 0,
        tab_scroll_view_w: -1.0,
            last_term_size: (80, 24),
            titlebar_hwnd,
            last_theme_dark: initial_dark,
            titlebar_restore_at: None,
            last_config_save: std::time::Instant::now(),
            last_update_check: std::time::Instant::now(),
            update_interval_edit: String::new(),
            config_save_failed: false,

            ctx,
            dir_exists_cache: HashMap::new(),
            title_width_cache: HashMap::new(),
            tab_metrics: None,
            pi_models: config::load_pi_models(),
            omp_models: config::load_omp_models(),
            opencode_models,
            opencode_load_err,
            opencode_default_model,
            panic_streak_ui: 0,
            panic_streak_logic: 0,
            model_settings_tab: 0,
            open_settings_sec: None,
            settings_sec_loaded: false,
            provider_name_edit: None,
            model_num_edit: None,
            bg_frame: 0,
search_query: String::new(),
            pending_relaunch: Vec::new(),
            wheel: terminal::Wheel::default(),
            title_wheel_hit: false,

        };

        // 恢复上次退出时打开中的终端页签：目录仍存在则重新拉起 TUI 会话。
        // 不在构造期 spawn：此时窗口未布局，只有估算尺寸，会走错尺寸启动路径；
        // 收集成 pending_restore，等首帧会话页签布局里按精确尺寸启动（见 ui()）。
        let default_cmd = app.config.settings.tui_command.clone();
        for (i, d) in saved_tabs.dirs.iter().enumerate() {
            if !Path::new(d).is_dir() {
                continue;
            }
            let name = app
                .config
                .projects
                .iter()
                .find(|p| p.path == *d)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| {
                    Path::new(d)
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| d.clone())
                });
            let cmd = saved_tabs.cmds.get(i).cloned().filter(|c| !c.is_empty()).unwrap_or_else(|| default_cmd.clone());
            app.pending_restore.push(PendingLaunch {
                title: name,
                dir: d.clone(),
                cmd,
            });
        }
        // 坐标换算：**老配置**里的 active 可能是「曾在设置页签上」的位置，而设置
        // 已经不是页签了，直接沿用会整体右移一格（落到隔壁会话上）。
        //
        // 规则：老版本只要出现过设置页签（settings_open 为 true，或 settings_pos
        // 非 0），下标 1 就是它，active 落在 1 上就当作「停在设置页」→ 回到首页；
        // 大于 1 的减一。新配置 settings_open 恒 false / settings_pos 恒 0，不做
        // 任何换算（否则每重启一次就左移一格，越恢复越偏）。
        let had_settings_tab = saved_tabs.settings_open || saved_tabs.settings_pos != 0;
        let saved_active = if !had_settings_tab || saved_active == 0 {
            saved_active
        } else if saved_active == 1 {
            0 // 老配置停在设置页签上 → 设置收起了，落回首页
        } else {
            saved_active - 1
        };
        // 这里 tabs 只有首页，不能按它裁剪（否则激活索引永远变成 0）；
        // 等恢复完成后，ui() 会按实际页签数裁剪。
        app.restore_active = Some(saved_active);

        // 每次启动自动检查一次更新。
        app.check_updates(true);
        app
    }

    /// 从当前页签实时计算 TabsState（与 on_exit 同一套规则），
    /// 供「页签变化立即落盘」的崩溃防护使用。
    fn current_tabs_state(&self) -> config::TabsState {
        // active 指向 dirs 数组中的页签（0=Home, 1=dirs[0], …）。
        // 必须按 dirs 实际过滤后的顺序计算索引，不能直接用 self.current：
        // self.current 是 tabs 全数组含 Home/已退出页签的索引，与 dirs 不对应。
        let active_sessions: Vec<&Session> = self
            .tabs
            .iter()
            .skip(1)
            .filter_map(|t| match t {
                Tab::Session(s) if !s.exited.load(Ordering::Acquire) => Some(s.as_ref()),
                _ => None,
            })
            .collect();
        let dirs: Vec<String> = active_sessions.iter().map(|s| s.dir.clone()).collect();
        let cmds: Vec<String> = active_sessions.iter().map(|s| s.cmd.clone()).collect();
        // 设置已不是页签：settings_open 旧字段落盘恒 false（留着只为读老配置，
        // 且不能写 true——老版本按它去恢复「设置页签」）。
        let settings_open = false;
        let kinds: Vec<TabKind> = self
            .tabs
            .iter()
            .map(|t| match t {
                Tab::Home => TabKind::Home,
                Tab::Placeholder { .. } => TabKind::Gone,
                Tab::Session(s) if s.exited.load(Ordering::Acquire) => TabKind::Gone,
                Tab::Session(_) => TabKind::Alive,
            })
            .collect();
        let (active, settings_pos) = restore_coords(&kinds, self.current);
        config::TabsState {
            dirs,
            cmds,
            active,
            settings_open,
            settings_pos,
        }
    }

    /// 静默落盘（不覆盖状态栏已有消息）；同一失败区间只在状态栏提示一次。
    /// 返回是否成功。
    fn persist_config(&mut self) -> bool {
        match config::save(&self.config) {
            Ok(()) => {
                self.config_save_failed = false;
                self.last_config_save = std::time::Instant::now();
                true
            }
            Err(e) => {
                if !self.config_save_failed {
                    self.config_save_failed = true;
                    self.status = Some(format!("保存配置失败: {e}"));
                }
                false
            }
        }
    }

    fn save_config(&mut self, msg: String) {
        match config::save(&self.config) {
            Ok(()) => {
                self.config_save_failed = false;
                self.last_config_save = std::time::Instant::now();
                self.status = Some(msg);
            }
            Err(e) => self.status = Some(format!("保存配置失败: {e}")),
        }
    }


/// 量出本帧会话页签区（首页/设置之外）的横向排布。
    ///
    /// 标题宽走缓存，与绘制共用同一个 `title_width_cache`：这里顺带把未量过的标题
    /// 排版一次，绘制时就零排版成本。
fn strip_geom_for_frame(
        &mut self,
        ui: &egui::Ui,
        font: egui::FontId,
        m: StripMetrics,
    ) -> StripGeom {
        let mut items: Vec<(usize, f32, bool)> = Vec::new();
        // 拆开字段借用：tabs 只读、title_width_cache 可写，于是键能直接借用
        // 标题串（String: Borrow<str>）而不用逐页签 clone（原实现每页签每帧两次
        // title.clone()）。
        let (tabs, cache) = (&self.tabs, &mut self.title_width_cache);
        for (i, tab) in tabs.iter().enumerate().skip(1) {
            let (title, has_close) = match tab {
                Tab::Session(s) => (&s.title, true),
                Tab::Placeholder { title } => (title, false),
                _ => continue, // 首页在固定区（设置是右下角浮层，压根不在 tabs 里）
            };
            let w = match cache.get(title.as_str()) {
                Some(&w) => w,
                None => {
                    let w = ui.ctx().fonts_mut(|f| {
                        f.layout_no_wrap(title.to_string(), font.clone(), Color32::TRANSPARENT)
                            .size()
                            .x
                    });
                    cache.insert(title.clone(), w);
                    w
                }
            };
            items.push((i, w, has_close));
        }
        strip_geom(&items, m)
    }

    /// 打开设置窗口（右下角「⚙ 设置」按钮 / 状态栏「新版本」提示都走这里）。
    ///
    /// 不再切页签：设置是浮层窗口，底下的会话/首页**保持原样**、终端照旧在跑，
    /// 关掉窗口就还在原来那页上（旧实现把设置做成常驻页签，一进去当前会话就
    /// 不再是「当前页签」，✅ 判定与输入路由全跟着变）。
    ///
    /// 每次都重读一份设置快照：上次没保存完的半行输入（新增命令框 / 编辑框）
    /// 不该挂到下一次打开。
    fn open_settings(&mut self) {
        self.settings_command = self.config.settings.tui_command.clone();
        self.settings_commands = self.config.settings.tui_commands.clone();
        self.settings_new_command.clear();
        self.settings_tool_dirs = self.config.settings.tool_paths.clone();
        self.settings_new_tool_dir.clear();
        // 判完成延迟输入框：每次打开都从当前配置回填，避免上次未失焦/未保存的残值。
        self.done_quiet_edit = format!("{:.2}", self.config.settings.done_quiet_ms as f64 / 1000.0);
        self.update_interval_edit =
            format!("{}", self.config.settings.update_check_interval_minutes);
        self.settings_open = true;
        // 打开动作发生在设置窗口绘制之前（状态栏提示 / 右下角按钮同帧调用）。
        self.settings_just_opened = true;
    }

    /// 关掉设置窗口。会话一个都不动（它不是页签），只把焦点还给原先那页。
    /// 不写状态栏：关闭是高频动作，刷一行「已收起设置」只会盖掉更新提示。
    fn close_settings(&mut self) {
        self.settings_open = false;
        self.refresh_focus();
    }

    /// 本帧设置窗口的左上角：两种来源二选一。
    ///
    /// * 用户拖过（`settings.settings_win_pos` 有值）→ 用存下的位置；
    /// * 没拖过 → 贴右下角（每帧现算，窗口缩放/最大化自动跟上）。
    ///
    /// 两种来源最后都夹进 `bounds`：缩小窗口、换显示器、拖到边外之后必须还
    /// 看得见，绝不能算出窗口外的坐标让用户「打不开设置」。
    fn settings_win_pos_of(&self, bounds: egui::Rect) -> egui::Pos2 {
        let p = match self.config.settings.settings_win_pos {
            Some([x, y]) => egui::pos2(x, y),
            None => {
                // 右下角：按钮已贴到角上，窗口再往里让开一圈，别顶着边缘。
                let sec = bounds.shrink(SETTINGS_WIN_MARGIN);
                egui::pos2(sec.right(), sec.bottom()) - egui::vec2(SETTINGS_WIN.w, SETTINGS_WIN.h)
            }
        };
        // 至少留一条标题栏在视野里（拖出去一半也还能抓回来）。
        egui::pos2(
            p.x.clamp(bounds.left() + 40.0 - SETTINGS_WIN.w, bounds.right() - 120.0),
            p.y.clamp(bounds.top(), bounds.bottom() - 40.0),
        )
    }

    fn refresh_focus(&mut self) {
        self.term_focused = matches!(self.tabs.get(self.current), Some(Tab::Session(_)));
        if !self.term_focused {
            self.screen = Screen::Main;
        }
    }

    /// 异步检查 GitHub Release 最新版本，结果回到状态栏（不弹窗，只显示在窗口底部）。
    /// silent=true（启动首检与每 10 分钟的定期检查）时不覆盖当前状态栏消息。
    /// 同时顺带检查 pi / opencode（同一份源表、同一线程内串行，避免启动时
    /// 一次拉起 3×12 个 curl 进程），结果各自变成状态栏的下载按钮。
    fn check_updates(&mut self, silent: bool) {
        self.last_update_check = std::time::Instant::now();
        if self.update_done {
            if !silent {
                self.status = Some("新版本已下载，重启后生效".to_string());
            }
        } else {
            if !silent {
                self.status = Some("正在检查更新…".to_string());
            }
            let tx = self.check_tx.clone();
            let redraw_tx = self.redraw_tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(fetch_latest_release());
                // try_send：通道满说明已有待处理重绘，本次唤醒请求可安全丢弃。
                let _ = redraw_tx.try_send(());
            });
        }
        self.check_tool_updates();
    }

    /// 「自动下载更新」开关打开时，把已探到的待下载项立即开工：
    /// 本软件的新版本 + pi / opencode 的新版本或未安装项。
    /// 正在下载 / 已装好待重启的项不动，避免重复起线程或覆盖重启提示。
    fn auto_start_pending_updates(&mut self) {
        if !self.config.settings.auto_download_update {
            return;
        }
        if !self.downloading && !self.update_done && let Some(tag) = self.update_latest.clone() {
            self.start_download(&tag);
        }
        for idx in 0..TOOL_SPECS.len() {
            self.auto_start_tool_download(idx);
        }
    }

    /// 单个工具的自动下载判定：与 `tool_entry_button_ui` 使用同一套
    /// [`tool_entry_kind`]，只有真的给出下载入口时才自动点下去。
    /// `missing` 且 `fresh_dir` 可用时自动安装到本软件目录（等价于点
    /// 「⬇ 安装 pi」）；已装在别处但本软件目录没有时则不自动另装一份，
    /// 避免未经用户同意就往软件目录塞 60MB+ 的副本。
    fn auto_start_tool_download(&mut self, idx: usize) {
        if !self.config.settings.auto_download_update || self.tools[idx].downloading {
            return;
        }
        let spec = &TOOL_SPECS[idx];
        let t = &self.tools[idx];
        let fresh_dir = fresh_tool_dir(spec);
        let fresh_present = fresh_dir
            .as_ref()
            .is_some_and(|d| d.join(spec.exe_name).is_file());
        let kind = tool_entry_kind(
            t.latest.is_some() && !t.missing,
            t.missing,
            fresh_present,
            fresh_dir.as_ref().is_some_and(|d| !d.as_os_str().is_empty()),
        );
        match kind {
            ToolEntryKind::Update => self.start_tool_download(idx, false),
            ToolEntryKind::InstallFresh if t.missing => self.start_tool_download(idx, true),
            ToolEntryKind::InstallFresh | ToolEntryKind::None => {}
        }
    }

    /// 检查 pi / opencode 的新版本（与自更新同一套多源逐个探查）。
    /// 一个后台线程里按 TOOL_SPECS 顺序串行跑：每个都是「先成功先得」，正常
    /// 1~2 秒一个，串行比各起一个线程更温和（启动检查不再瞬时拉起 24 个 curl）。
    fn check_tool_updates(&mut self) {
        let tx = self.tool_tx.clone();
        let redraw_tx = self.redraw_tx.clone();
        // 正在下载/替换中的工具不打断：装到一半再报个「有新版本」纯属噪声。
        let ids: Vec<usize> = (0..TOOL_SPECS.len())
            .filter(|&i| !self.tools[i].downloading)
            .collect();
        let dirs = self.tool_search_dirs();
        let use_path = self.config.settings.tool_search_path;
        std::thread::spawn(move || {
            for idx in ids {
                let ev = check_tool_update(idx, dirs.clone(), use_path);
                let _ = tx.send((idx, ev));
                let _ = redraw_tx.try_send(());
            }
        });
    }

    /// 「检查更新」找 pi / opencode 用的条目列表（不硬编码任何路径）：
    /// 本软件 exe 所在目录（current_exe 的父目录，运行时得出）打头，再接
    /// 配置里的路径（启动时已自动补齐本软件同级目录下的 pi / opencode，
    /// 用户可改成别的机器布局），最后（可选）扫 PATH。
    fn tool_search_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = software_dir().into_iter().collect();
        for d in &self.config.settings.tool_paths {
            let p = PathBuf::from(d.trim());
            if p.as_os_str().is_empty() || dirs.contains(&p) {
                continue;
            }
            dirs.push(p);
        }
        dirs
    }

    /// 后台下载并安装单个工具的新版本（tag 为空 = 本机没装过，装到软件同级
    /// 目录）。流程与自更新同构：候选链下 zip 到 .new → 解压到暂存目录 →
    /// 备份旧 exe 为 .old → install_update 三段式替换 → 同步其余文件（pi）→
    /// 清理暂存。失败 3 秒后自动重试，坏源在 download_chain 内已被剔除；用户
    /// 取消立即退出。
    /// 起一个工具的下载/安装作业。`into_fresh=true` = 强制装进「本软件同级
    /// 目录」（而不管状态里记的 install_dir 在哪）：用于「装到本软件目录」
    /// 那条入口——本机 PATH 里那份不动，这里另装一份自锁版本（pi 进同名子
    /// 目录，opencode 平铺）。取不到可写目录就不开工，不给假入口。
    fn start_tool_download(&mut self, idx: usize, into_fresh: bool) {
        if self.tools[idx].downloading {
            return;
        }
        let spec = &TOOL_SPECS[idx];
        let install_dir = if into_fresh {
            match fresh_tool_dir(spec) {
                Some(d) if !d.as_os_str().is_empty() => d,
                _ => return,
            }
        } else {
            self.tools[idx].install_dir.clone()
        };
        if install_dir.as_os_str().is_empty() {
            return;
        }
        // 目标目录与状态保持一致：装完之后 Done/失败重来都指着同一个位置。
        self.tools[idx].install_dir = install_dir.clone();
        // 本机未安装（missing）时 latest 为空，版本号由作业内现查。
        let tag = self.tools[idx].latest.clone();
        self.tools[idx].downloading = true;
        self.tools[idx].latest = None;
        self.tools[idx].progress = None;
        // 记住本轮在装的 tag：作业结束（失败/取消/被占用）时用它把下载按钮
        // 重新点亮，用户可直接再点一次重试，而不必等下次「检查更新」。
        // 首次安装没有 tag（None）——按钮靠 missing 标记继续显示。
        self.tools[idx].pending_tag = tag.clone();
        self.status = Some(match &tag {
            Some(t) => format!("正在下载 {} {t}…", spec.label),
            None => format!("正在下载安装 {}…", spec.label),
        });
        self.tool_cancel[idx].store(false, Ordering::Relaxed);
        let (ptx, prx) = std::sync::mpsc::channel();
        let cancel = self.tool_cancel[idx].clone();
        let tx = self.tool_tx.clone();
        let redraw_tx = self.redraw_tx.clone();
        // 进度中继：download_chain 往 ptx 写 (已下载, 总数)，这里转成工具事件
        // 走同一条通道（否则要同时管两条通道还得额外唤醒 UI）。prx 的发送端
        // 随作业线程退出而掉落，try_recv 返回断开即收工。
        {
            let tx = self.tool_tx.clone();
            let redraw_tx = self.redraw_tx.clone();
            std::thread::spawn(move || {
                loop {
                    match prx.try_recv() {
                        Ok((d, t)) => {
                            let _ = tx.send((idx, ToolEvent::Progress(d, t)));
                            let _ = redraw_tx.try_send(());
                        }
                        // 发送端还没掉（正在下载）也不能空转：原来这个 while
                        // let Ok(..) = try_recv 是纯忙等，opencode 的 62MB 要下
                        // 几十秒，期间整个核心一直 100% 占着，UI 都被抢。
                        Err(TryRecvError::Empty) => {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                        }
                        Err(TryRecvError::Disconnected) => return, // 作业结束
                    }
                }
            });
        }
        std::thread::spawn(move || {
            run_tool_update(idx, tag, install_dir, ptx, cancel, tx.clone(), redraw_tx);
            let _ = tx.send((idx, ToolEvent::Finished));
        });
    }

    /// 当前 exe 的正式路径：unlock_exe 启动时把运行映像改名成 {name}.running，
    /// current_exe() 返回的是 .running 锁定路径；更新替换和重启都必须在正式名
    /// 上操作（该名字空闲可写）。
    fn canonical_exe_path(exe: PathBuf) -> PathBuf {
        let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if let Some(base) = name.strip_suffix(".running") {
            exe.with_file_name(base)
        } else {
            exe
        }
    }

    /// 后台下载更新：下载到 .new 文件，完成后替换旧 exe。
    fn start_download(&mut self, tag: &str) {
        if self.downloading {
            return;
        }
        self.downloading = true;
        self.update_done = false; // 新一轮下载，重启按钮回到待完成态。
        self.dl_progress = None;
        self.status = Some(format!("正在下载 {tag}…"));
        // 重置取消信号
        self.cancel_download.store(false, std::sync::atomic::Ordering::Relaxed);
        let tag = tag.to_string();
        let (ptx, prx) = std::sync::mpsc::channel();
        self.download_progress_rx = Some(prx);
        let cancel = self.cancel_download.clone();
        let redraw_tx = self.redraw_tx.clone();
        let status_tx = self.check_tx.clone();
        // 在 UI 线程确定正式名并记住：安装兜底可能把运行映像 rename 成 .old，
        // 之后 current_exe() 返回的将不再是正式名，重启必须用这里记住的路径。
        let final_path = std::env::current_exe()
            .map(Self::canonical_exe_path)
            .unwrap_or_else(|_| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("TUIProjectManager.exe")
            });
        self.update_final = Some(final_path.clone());
        std::thread::spawn(move || {
            let exe_path = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .unwrap_or_else(|| PathBuf::from("."));
            // 失败后按退避重试，**封顶 MAX_SELF_UPDATE_ATTEMPTS 次**。坏源在
            // download_chain 内已被剔除、install 校验失败（BadDownload）也会
            // 清掉续传残留换源重下；封顶后不再无限循环，收手并提示手动重试。
            // 关键：每轮都换网络通道/源并重新探活——同一条死路重试 5 次没有意义。
            //  1 = 代理（检测到则走代理，否则跳过到直连）；
            //  2 = 直连（若第 1 轮已是直连则跳到镜像）；
            //  3+ = 镜像源兜底（直连放后面）。
            let mut attempt = 1u32;
            let mut installed_new: PathBuf; // 成功装入的 .new（供完成日志）
            loop {
                // 用户取消时跳出重试循环
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = status_tx.send(("下载已取消".to_string(), None));
                    let _ = redraw_tx.try_send(());
                    return;
                }
                let proxy = detect_proxy_url();
                let (mode, prefer_mirror_now) = match attempt {
                    1 => (proxy.clone().map(NetOverride::Proxy).unwrap_or(NetOverride::Direct), false),
                    2 if proxy.is_some() => (NetOverride::Direct, false),
                    _ => (NetOverride::Direct, true),
                };
                let mode_label = if prefer_mirror_now {
                    "镜像（直连兜底）".to_string()
                } else {
                    net_mode_label_from(&mode)
                };
                set_net_override(mode);
                set_prefer_mirror(prefer_mirror_now);
                let new_path = match download_update(&tag, &exe_path, ptx.clone(), &cancel) {
                    Ok(p) => p,
                    Err(e) => {
                        if attempt >= MAX_SELF_UPDATE_ATTEMPTS {
                            let _ = status_tx.send((
                                format!(
                                    "已停止自动重试：连续 {MAX_SELF_UPDATE_ATTEMPTS} 次下载失败（网络: {mode_label}，最后一次: {e}）；请检查网络后手动点「⬇ 下载」重试"
                                ),
                                None,
                            ));
                            let _ = redraw_tx.try_send(());
                            return;
                        }
                        let wait = retry_backoff(attempt);
                        let next_mode = retry_mode_label(attempt + 1);
                        let _ = status_tx.send((
                            format!(
                                "下载失败（第 {attempt}/{MAX_SELF_UPDATE_ATTEMPTS} 次，网络: {mode_label}）: {e}，{} 秒后切换 {next_mode} 重试…",
                                wait.as_secs()
                            ),
                            None,
                        ));
                        let _ = redraw_tx.try_send(());
                        // 可中断等待：按「✕ 取消」即刻收手，不用等满退避。
                        if sleep_until_cancel(&cancel, wait) {
                            let _ = status_tx.send(("下载已取消".to_string(), None));
                            let _ = redraw_tx.try_send(());
                            return;
                        }
                        attempt += 1;
                        continue;
                    }
                };
                let new_file = PathBuf::from(&new_path);
                installed_new = new_file.clone();
                // 无论资产名是小写 tui-project-manager.exe 还是历史大写名，最终都落到
                // 正式名（unlock_exe 启动时把运行映像挪成 .running 腾出的空闲名）。
                let old_path = final_path.with_extension("exe.old");
                // copy 目标已存在则直接覆盖（.old 始终保留最新旧版），失败不阻断替换。
                // 注意该提示不能含「失败」字样：UI 按关键字把 downloading 复位，避免干扰安装。
                if let Err(e) = std::fs::copy(&final_path, &old_path) {
                    let _ = status_tx.send((
                        format!("提示: 旧版备份 {old_path:?} 未完成（{e}），不影响替换"),
                        None,
                    ));
                    let _ = redraw_tx.try_send(());
                }
                match install_update(&new_file, &final_path, &old_path, &|msg: &str| {
                    let _ = status_tx.send((msg.to_string(), None));
                    let _ = redraw_tx.try_send(());
                }) {
                    InstallOutcome::Done => break,
                    InstallOutcome::Occupied => {
                        // 安装失败：保留 .new 与 .old 供排查/手动处理，稍后可重新下载。
                        return;
                    }
                    InstallOutcome::BadDownload => {
                        // 清掉全部 .c{i}.new 续传残留，避免下一轮 -C - 把坏文件续传
                        // 拼成残缺 exe；3 秒后整链重新逐链下载（坏源已被剔除）。
                        if let Some(dir) = new_file.parent() {
                            if let Ok(rd) = std::fs::read_dir(dir) {
                                for e in rd.flatten() {
                                    let n = e.file_name().to_string_lossy().into_owned();
                                    if n.ends_with(".new") {
                                        let _ = std::fs::remove_file(e.path());
                                    }
                                }
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_secs(3));
                        attempt += 1;
                    }
                }
            }
            log_update(&format!(
                "下载 替换完成：{installed_new:?} → {final_path:?}（旧版已备份 .exe.old）"
            ));
            let _ = status_tx.send((
                format!("下载完成！请手动重启应用以使用新版本 {tag}"),
                None,
            ));
            let _ = redraw_tx.try_send(());
        });
    }

    /// 重启应用：以新进程启动当前 exe（透传原参数）后关闭本进程。
    /// 新 exe 已替换到当前路径，重启即加载新版。
    /// 有运行中的会话时先确认——与关软件同款，避免静默杀掉正在跑的任务。
    fn restart_app(&mut self) {
        let running = self.running_tab_count();
        if running > 0 {
            self.confirm = Some(ConfirmDialog::RestartApp { running });
            return;
        }
        self.do_restart();
    }

    /// 确认后的实际重启：spawn 新进程并退出本进程。
    fn do_restart(&mut self) {
        log_update("重启应用：spawn 新进程并退出");
        // 必须启动正式名（新 exe 替换到正式名）。优先用安装时记住的路径：
        // 安装兜底可能把运行映像 rename 成 .old，current_exe() 不再等于正式名，
        // 现算会指向旧版本；否则去掉 .running 后缀现算。
        let exe = self
            .update_final
            .clone()
            .or_else(|| std::env::current_exe().ok().map(Self::canonical_exe_path))
            .unwrap_or_else(|| PathBuf::from("TUIProjectManager.exe"));
        let mut cmd = std::process::Command::new(&exe);
        // 透传启动参数（如 --restore），保持与会话恢复行为一致。
        cmd.args(std::env::args().skip(1));
        match cmd.spawn() {
            Ok(_) => {
                // Windows 下子进程不随父进程退出而终止，先起新进程再关自身。
                // 正常退出路径会触发配置（窗口位置/大小）保存。
                self.close_confirmed = true;
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => {
                log_update(&format!("重启应用 启动新进程失败: {e}"));
                self.status = Some(format!("启动新进程失败: {e}"));
                self.update_done = false; // 允许再次点击重试。
            }
        }
    }

    /// 后台 spawn 完成的应用注册：给会话同步深浅主题后原样返回，供插入页签。
    fn apply_theme_to(&self, result: Result<Session, String>) -> Result<Session, String> {
        if let Ok(sess) = &result {
            sess.theme_dark
                .store(self.effective_dark(), std::sync::atomic::Ordering::Relaxed);
        }
        result
    }

    fn launch_selected(&mut self) {
        let Some(project) = self.config.projects.get(self.selected_project).cloned() else {
            self.status = Some("请先在左侧选择一个项目".to_string());
            return;
        };
        let exists = Path::new(&project.path).is_dir();
        if !exists {
            self.status = Some(format!("目录不存在，无法启动: {}", project.path));
            return;
        }
        for (i, tab) in self.tabs.iter().enumerate() {
            if let Tab::Session(s) = tab
                && s.dir == project.path
                && !s.exited.load(Ordering::Acquire)
            {
                self.current = i;
                self.term_focused = true;
                self.status = Some(format!("已切换到会话: {}", s.title));
                return;
            }
        }
        // 不在点击帧直接 spawn：此时还在首页布局，拿不到会话页签的真实可用面积；
        // 旧实现的估算（窗口宽-左栏 300px、高-64px）与会话页签全宽实际面积恒差一截，
        // TUI 启动即按估算尺寸整屏画页，首帧 resize 事件偶发丢失 → 页面尺寸对不上。
        // 推迟到下一帧会话页签布局里按精确尺寸启动（见 ui() 的 pending_launch）。
        self.pending_launch.push(PendingLaunch {
            title: project.name.clone(),
            dir: project.path,
            cmd: self.config.settings.tui_command.clone(),
        });
        self.status = Some(format!("正在启动: {}", project.name));
    }

    /// cmd /c 命令串里的目录参数：含空白时交给引号保护，否则 ^ 转义 cmd 特殊字符。
    // 测试仅在内嵌 test 构建中使用 cmd_arg（命令串参数转义规则回归）；
    // 生产构建无任何调用点，属于预期死代码，靠 cfg_attr 在非 test 下放行。
    #[cfg(windows)]
    #[cfg_attr(not(test), allow(dead_code))]
    fn cmd_arg(dir: &str) -> String {
        if dir.chars().any(char::is_whitespace) {
            dir.to_string()
        } else {
            let mut o = String::new();
            for c in dir.chars() {
                match c {
                    '^' => o.push_str("^^"),
                    '&' | '|' | '<' | '>' | '(' | ')' => {
                        o.push('^');
                        o.push(c);
                    }
                    _ => o.push(c),
                }
            }
            o
        }
    }

    /// 用系统文件管理器打开目录，结果写入状态栏。
    ///
    /// Windows 下不用 `Command::new("explorer").spawn()`：GUI 子系统的进程若
    /// 标准句柄处于异常状态（被关闭 / 指向已失效的管道），CreateProcess 继承
    /// 句柄时会直接失败并报 `句柄无效 (os error 6)`，哪怕目录本身完全正常。
    /// ShellExecuteExW 由 shell 负责打开目录，不继承这些句柄，规避该问题。
    ///
    /// 注意 SHELLEXECUTEINFOW 的字段顺序必须和 Win32 完全一致；此前旧结构把
    /// lpFile/lpParameters/lpDirectory 排错、且漏了 hKeyClass，等价于把 show=1
    /// 当指针传给 shell，仍可能随机失败。这里按官方定义逐字段对齐。
    fn open_explorer(&mut self, dir: impl AsRef<Path>) {
        #[cfg(windows)]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;

            #[repr(C)]
            struct ShellExecuteInfoW {
                cb_size: u32,
                mask: u32,
                hwnd: isize,
                verb: *const u16,
                file: *const u16,
                params: *const u16,
                directory: *const u16,
                show: i32,
                inst_app: isize,
                id_list: isize,
                class_name: *const u16,
                key_class: isize,
                hot_key: u32,
                icon_or_monitor: isize,
                process: isize,
            }
            const SEE_MASK_NOASYNC: u32 = 0x100;
            const SEE_MASK_FLAG_NO_UI: u32 = 0x400;
            const SW_SHOWNORMAL: i32 = 1;

            unsafe extern "system" {
                fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
            }

            // ShellExecuteExW 不继承我们的标准句柄，但路径本身仍要先确认存在；
            // canonicalize 把相对路径固定下来。
            let raw = dir.as_ref();
            let path = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());
            if !path.is_dir() {
                self.status = Some(format!("目录不存在: {}", raw.display()));
                return;
            }

            // canonicalize 产出 \\?\ 前缀；Shell 对普通 Win32 路径更稳。
            // 直接按 UTF-16 单元剥离，避免 to_string_lossy 把非法 Unicode 路径改坏。
            fn shell_wide(path: &Path) -> Vec<u16> {
                let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
                const BS: u16 = b'\\' as u16;
                const Q: u16 = b'?' as u16;
                if wide.starts_with(&[BS, BS, Q, BS, b'U' as u16, b'N' as u16, b'C' as u16, BS]) {
                    // \\?\UNC\server\share → \\server\share
                    let mut out = vec![BS, BS];
                    out.extend_from_slice(&wide[8..]);
                    out.push(0);
                    out
                } else if wide.starts_with(&[BS, BS, Q, BS]) {
                    // \\?\C:\dir → C:\dir
                    let mut out = wide[4..].to_vec();
                    out.push(0);
                    out
                } else {
                    let mut out = wide;
                    out.push(0);
                    out
                }
            }
            let wide_file = shell_wide(&path);
            let wide_verb: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
            let mut info = ShellExecuteInfoW {
                cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
                mask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
                hwnd: 0,
                verb: wide_verb.as_ptr(),
                file: wide_file.as_ptr(),
                params: std::ptr::null(),
                directory: std::ptr::null(),
                show: SW_SHOWNORMAL,
                inst_app: 0,
                id_list: 0,
                class_name: std::ptr::null(),
                key_class: 0,
                hot_key: 0,
                icon_or_monitor: 0,
                process: 0,
            };

            fn shell_error_text(inst_app: isize, fallback: std::io::Error) -> String {
                match inst_app as i32 {
                    0 => fallback.to_string(),
                    2 => "系统找不到文件".to_string(),
                    3 => "系统找不到路径".to_string(),
                    4 => "没有关联程序或文件权限不足".to_string(),
                    5 => "拒绝访问".to_string(),
                    8 => "内存不足".to_string(),
                    26 => "共享冲突".to_string(),
                    27 => "未找到关联程序".to_string(),
                    28 => "没有关联程序完成该操作".to_string(),
                    29 => "DDE 事务失败".to_string(),
                    30 => "DDE 忙".to_string(),
                    31 => "DDE 请求失败".to_string(),
                    n if n > 32 => fallback.to_string(),
                    n => format!("ShellExecuteExW 错误码 {n}（{}）", fallback),
                }
            }

            let ok = unsafe { ShellExecuteExW(&mut info) } != 0 && info.inst_app > 32;
            if ok {
                self.status = Some(format!("已打开目录: {}", raw.display()));
            } else {
                let last = std::io::Error::last_os_error();
                self.status = Some(format!(
                    "打开目录失败: {}",
                    shell_error_text(info.inst_app, last)
                ));
            }
        }
        #[cfg(not(windows))]
        {
            match std::process::Command::new("xdg-open").arg(dir.as_ref()).spawn() {
                Ok(_) => self.status = Some(format!("已打开目录: {}", dir.as_ref().display())),
                Err(e) => self.status = Some(format!("打开目录失败: {e}")),
            }
        }
    }

    /// 在 PATH 里定位 VS Code CLI：只认实际存在的 code.cmd / code.exe / Code.exe。
    /// 不写死安装目录；调用处用绝对路径，避免 cmd 自己的查找/PATHEXT 差异。
    fn vscode_cli_in(path: &std::ffi::OsStr) -> Option<PathBuf> {
        #[cfg(windows)]
        let (names, exts) = (["code", "Code"], [".cmd", ".exe"]);
        #[cfg(not(windows))]
        let (names, exts) = (["code"], [""]);
        std::env::split_paths(path).find_map(|dir| {
            names.iter().find_map(|name| {
                exts.iter()
                    .map(|ext| dir.join(format!("{name}{ext}")))
                    .find(|p| p.is_file())
            })
        })
    }

    /// 进程环境可能是安装 VS Code 之前继承来的旧 PATH：把注册表里持久化的
    /// 用户/系统 PATH 补在后面再找，仍不写死任何安装路径。
    #[cfg(windows)]
    fn vscode_search_path() -> std::ffi::OsString {
        use std::os::windows::process::CommandExt;
        let fallback = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs: Vec<PathBuf> = std::env::split_paths(&fallback).collect();
        for key in [
            r"HKCU\Environment",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ] {
            let Ok(out) = std::process::Command::new("reg")
                .args(["query", key, "/v", "Path"])
                .creation_flags(0x0800_0000)
                .output()
            else {
                continue;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let Some(line) = text
                .lines()
                .find(|l| l.contains("REG_SZ") || l.contains("REG_EXPAND_SZ"))
            else {
                continue;
            };
            let Some((_, value)) = line
                .split_once("REG_EXPAND_SZ")
                .or_else(|| line.split_once("REG_SZ"))
            else {
                continue;
            };
            for dir in std::env::split_paths(value.trim()) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        std::env::join_paths(dirs).unwrap_or(fallback)
    }

    /// 用 VS Code 打开目录：从 PATH 解析出 CLI 绝对路径后再调用。
    fn open_in_vscode(&mut self, dir: &str) {
        #[cfg(windows)]
        let path = Self::vscode_search_path();
        #[cfg(not(windows))]
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Some(cli) = Self::vscode_cli_in(&path) else {
            self.status = Some(
                "打开 VS Code 失败：PATH 中未找到 code（安装时勾选「添加到 PATH」后重启本软件）".into(),
            );
            return;
        };

        #[cfg(windows)]
        let result = {
            use std::io::Write;
            use std::os::windows::process::CommandExt;
            // cmd /c 按系统代码页（GBK）解释命令行，中文路径会乱码：写 UTF-8
            // 临时 .cmd + chcp 65001。CLI 用上面解析出的绝对路径，不再依赖
            // cmd 自己的 PATH/PATHEXT 查找；% 在 .cmd 里会被环境变量展开，需转义。
            let bat = std::env::temp_dir().join("tpm_open_vscode.cmd");
            let content = format!(
                "@chcp 65001 >nul\r\n@\"{}\" --new-window \"{}\"\r\n",
                cli.display(),
                dir.replace('%', "%%")
            );
            let written = match std::fs::File::create(&bat) {
                Ok(mut f) => f.write_all(content.as_bytes()).is_ok(),
                Err(_) => false,
            };
            if written {
                let out = std::process::Command::new("cmd")
                    .args(["/c", bat.to_str().unwrap_or("")])
                    .creation_flags(0x0800_0000)
                    .output();
                let _ = std::fs::remove_file(&bat);
                out
            } else {
                Err(std::io::Error::other("无法写临时 .cmd"))
            }
        };

        #[cfg(not(windows))]
        let result = std::process::Command::new(cli).arg(dir).output();

        match result {
            Ok(o) if o.status.success() => {
                self.status = Some(format!("已在 VS Code 中打开: {dir}"));
            }
            // 旧实现把任何非零退出都报成「未找到 code 命令」，真正原因被吞掉。
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let detail = stderr.trim();
                self.status = Some(if detail.is_empty() {
                    format!("打开 VS Code 失败（code 退出码 {}）", o.status)
                } else {
                    format!("打开 VS Code 失败: {detail}")
                });
            }
            Err(e) => self.status = Some(format!("打开 VS Code 失败: {e}")),
        }
    }

    /// 页签会话是否仍在运行（用于二次确认文案）。
    /// 仅 🔄/加载/❓/⚠ 视为“运行中”需要确认；✅/空闲不打断（与“空闲不二次确认”一致）。
    fn tab_is_running(&self, idx: usize) -> bool {
        let Some(Tab::Session(s)) = self.tabs.get(idx) else { return false };
        if s.exited.load(Ordering::Acquire) {
            return false;
        }
        let now_ms = crate::now_ms();
        let icon = session_icon_code(
            s,
            s.has_been_viewed.load(Ordering::Relaxed),
            now_ms,
            self.config.settings.done_quiet_ms,
        );
        matches!(icon, ICON_BUSY | ICON_BLOCKED | ICON_WARN)
    }

    fn running_tab_count(&self) -> usize {
        (0..self.tabs.len()).filter(|&i| self.tab_is_running(i)).count()
    }

    /// 统一入口：验证页签状态；运行中弹确认，空闲直接执行。
    fn request_tab_op(&mut self, op: TabOp, index: usize) {
        match &op {
            TabOp::CloseMany(scope) => {
                let indices = tab_close_indices(*scope, index, self.tabs.len());
                let count = indices.len();
                if count == 0 {
                    return;
                }
                let running = indices.clone().any(|i| self.tab_is_running(i));
                let (title, dir) = match self.tabs.get(index) {
                    Some(Tab::Session(s)) => (s.title.clone(), s.dir.clone()),
                    Some(Tab::Placeholder { title }) => (title.clone(), String::new()),
                    _ => (String::new(), String::new()),
                };
                // ponytail: idle targets need no confirmation; running ones still do (data-loss guard).
                if !running {
                    self.apply_tab_op(op, index, &title, &dir);
                    return;
                }
                self.confirm = Some(ConfirmDialog::TabOperation {
                    op,
                    index,
                    title,
                    dir,
                    running,
                    count,
                });
            }
            _ => {
                let Some(tab) = self.tabs.get(index) else { return };
                let (title, dir) = match tab {
                    Tab::Session(s) => (s.title.clone(), s.dir.clone()),
                    Tab::Placeholder { title } => (title.clone(), String::new()),
                    Tab::Home => return,
                };
                // 切换命令若目标与当前一致，不弹窗。
                if let TabOp::SwitchCommand(cmd) = &op {
                    if let Tab::Session(s) = tab {
                        if s.cmd.trim() == cmd.trim() {
                            return;
                        }
                    }
                }
                let running = self.tab_is_running(index);
                if !running {
                    self.apply_tab_op(op, index, &title, &dir);
                    return;
                }
                self.confirm = Some(ConfirmDialog::TabOperation {
                    op,
                    index,
                    title,
                    dir,
                    running,
                    count: 1,
                });
            }
        }
    }

    /// 批量关闭页签：倒序删，前面的页签先移走不会让后面的下标失效。
    fn close_tabs(&mut self, scope: CloseScope, clicked: usize) {
        for i in tab_close_indices(scope, clicked, self.tabs.len()).rev() {
            self.close_session(i);
        }
    }

    /// 确认后执行页签操作（与 request_tab_op 配对）。
    fn apply_tab_op(&mut self, op: TabOp, index: usize, title: &str, dir: &str) {
        match op {
            TabOp::CloseMany(scope) => {
                // 弹窗期间可能有变动，按当前状态重新计算范围。
                let anchor = self.resolve_tab_index(index, title, dir).unwrap_or(index);
                self.close_tabs(scope, anchor);
            }
            TabOp::CloseOne => {
                if let Some(i) = self.resolve_tab_index(index, title, dir) {
                    self.close_session(i);
                }
            }
            TabOp::Restart => {
                if let Some(i) = self.resolve_tab_index(index, title, dir) {
                    self.restart_tab(i);
                }
            }
            TabOp::SwitchCommand(cmd) => {
                if let Some(i) = self.resolve_tab_index(index, title, dir) {
                    self.switch_tab_command(i, cmd);
                }
            }
        }
    }

    /// 弹窗期间页签可能重排：优先用原下标命中同一 title+dir，否则按 title+dir 搜索。
    fn resolve_tab_index(&self, index: usize, title: &str, dir: &str) -> Option<usize> {
        let matches = |t: &Tab| match t {
            Tab::Session(s) => s.title == title && s.dir == dir,
            Tab::Placeholder { title: ttitle } => ttitle == title && dir.is_empty(),
            Tab::Home => false,
        };
        if self.tabs.get(index).is_some_and(matches) {
            return Some(index);
        }
        self.tabs.iter().position(matches)
    }

    fn relaunch_session(&mut self, dir: String, title: String) {
        self.pending_relaunch.push(PendingRelaunch {
            tab_index: self.tabs.len(),
            title,
            dir,
            cmd: self.config.settings.tui_command.clone(),
        });
    }

    fn close_session(&mut self, idx: usize) {
        // 首页（0）是页面不是会话，不可关闭；其余都是会话页签。
        if idx == 0 || idx >= self.tabs.len() {
            return;
        }
        // 将 child 和 master 都移到后台线程异步清理：
        // - Child::drop / Child::kill() 在 Windows 上调用 WaitForSingleObject
        //   等待进程退出，阻塞 UI 线程 100-500ms。
        // - MasterPty::drop 在 Windows 上调用 ClosePseudoConsole，可能阻塞。
        // kill_in_background 取走两者，tabs.remove() 触发的 Session::Drop
        // child=None + master=None，零阻塞，UI 线程立即返回。
        if let Some(Tab::Session(s)) = self.tabs.get_mut(idx) {
            s.kill_in_background();
        }
        self.tabs.remove(idx);
        // 关的是当前页签**前面**的页签 → 后面元素左移，current 须同步减一；
        // 否则选中位/前台标记/输入路由整体错位一格，后台状态判定跟着错。
        if idx < self.current {
            self.current -= 1;
        }
        if self.current >= self.tabs.len() {
            self.current = self.tabs.len().saturating_sub(1);
        }
        if self.current == 0 {
            self.screen = Screen::Main;
        }
        self.refresh_focus();
        self.status = Some("已关闭会话".to_string());
    }

    /// 会话页签拖动落位：把 from 移到「原索引空间」的插入点 target（1..=len）。
    /// 0 是固定的首页，不在可移动范围内（设置已不是页签，不再占位）。
fn move_tab(&mut self, from: usize, target: usize) {
        let len = self.tabs.len();
        // 固定区不参与重排：首页恒在 0。落点不得插到它前面。
        let fixed_end = 1;
        if from < fixed_end || from >= len || target == 0 || target > len {
            return;
        }
        let mut new_p = if target > from { target - 1 } else { target };
        if new_p < fixed_end {
            new_p = fixed_end;
        }
        if new_p >= len || new_p == from {
            return;
        }
        let c = self.current;
        let tab = self.tabs.remove(from);
        self.tabs.insert(new_p, tab);
        // 重排后修 current：元素本身落到 new_p；其余位置随移除/插入平移。
        self.current = match c.cmp(&from) {
            std::cmp::Ordering::Equal => new_p,
            std::cmp::Ordering::Greater => {
                let c2 = c - 1;
                if c2 >= new_p {
                    c2 + 1
                } else {
                    c2
                }
            }
            std::cmp::Ordering::Less => {
                if c >= new_p {
                    c + 1
                } else {
                    c
                }
            }
        };
    }

    /// 项目列表中把 from 移到插入点 insert_at（0..=len）。0 无固定项，全列表可移动。
    /// 选中索引随重排修正，之后调用方负责 save_config 持久化。
    fn move_project(&mut self, from: usize, insert_at: usize) {
        let len = self.config.projects.len();
        if from >= len || insert_at > len {
            return;
        }
        let new_p = if insert_at > from { insert_at - 1 } else { insert_at };
        if new_p == from {
            return;
        }
        let sel = self.selected_project;
        let p = self.config.projects.remove(from);
        self.config.projects.insert(new_p, p);
        // 重排后修选中索引：元素本身落到 new_p；其余位置随移除/插入平移。
        self.selected_project = match sel.cmp(&from) {
            std::cmp::Ordering::Equal => new_p,
            std::cmp::Ordering::Greater => {
                let s2 = sel - 1;
                if s2 >= new_p {
                    s2 + 1
                } else {
                    s2
                }
            }
            std::cmp::Ordering::Less => {
                if sel >= new_p {
                    sel + 1
                } else {
                    sel
                }
            }
        };
    }

    /// 「内容停止稳定计时 + 执行完成通知」状态机：原在 tab_bar() 渲染路径，
    /// 挪进 logic() 与退出判定（update_exited）同源同帧执行——不再依赖页签栏
    /// 渲染，最小化/遮挡时也随 IDLE_HEARTBEAT_MS 心跳走，恢复后按已过时长补判。
    /// ponytail: 若系统挂起最小化时的 repaint 心跳，通知会延迟到唤醒后 500ms。
    /// 触发判定与页签 ✅ 图标**同一份完成态**（`Session::state_done`，
    /// 由 `refresh_tab_state` 算；`state_done == true` 即该次快照的图标码为 ✅）。
    /// 启动即 viewed=true，闲置页签（仅 shell 提示符、
    /// 无新输出轮）永不弹「任务完成」+ 任务栏闪烁；只有用户没看过的真任务
    /// 输出轮（阅读循环在加载期后复位 viewed）才提醒。
    fn update_done_states(&mut self, ctx: &egui::Context) {
        let now_ms = crate::now_ms();
        let app_fg = crate::app_is_foreground(self.titlebar_hwnd, ctx.input(|i| i.focused));
        // 提醒开关（先拷出来：循环里握着 self.tabs 的可变借用）。
        let (toast_on, flash_on) = (
            self.config.settings.notify_toast,
            self.config.settings.notify_flash,
        );
        for (i, tab) in self.tabs.iter().enumerate() {
            if let Tab::Session(s) = tab {
                // 完成态 = 与图标同一判据：只有图标码为 ✅ 的快照才为 true
                // （进程还活着、非启动加载中、成规模内容变化停止 ≥3s、画面
                // 不在高频动、未查看）。内容时间戳只被「≥MIN_CONTENT_CELLS 格
                // 的变化」刷新：转义重绘、秒表、时钟都不会让它新鲜 → 这类会话
                // 不会因 done 横跳而循环弹「任务完成」+ 闪烁；画面高频动负责
                // 屏幕还在变就挡在完成之外（见 DONE_QUIET_MS）。
                // 最快 1s 重算一次，见 refresh_tab_state。
                refresh_tab_state(s, now_ms, self.config.settings.done_quiet_ms);
                let done = s.state_done.load(Ordering::Relaxed);
                // 「执行完成」提醒：进入完成态后需稳定停留 DONE_STABLE_MS（2s）
                // 才弹系统通知 + 任务栏闪烁。稳定窗口过滤误触发：周期输出在
                // 🔄↔边界横跳时（再有输出 → done=false → 清零）重置计时。
                // 静默判据：仅「用户正看着」（当前页签**且**应用在前台）才清零
                // 计时不打扰；**失焦或切走**都重新计时，与 update_exited 的「运行
                // 结束」语义一致。失焦的当前页签同样要计时：人不在屏幕前，任务
                // 跑完了就该弹（watched）。
                if done {
                    let since = s.done_since_ms.load(Ordering::Relaxed);
                    if watched(i == self.current, app_fg) {
                        // 用户正盯着：视为已知晓，清零计时（切走/失焦后再重新
                        // 计 DONE_STABLE_MS）。done_notified 不动——本轮已看见
                        // 内容，不再弹窗。
                        s.done_since_ms.store(0, Ordering::Relaxed);
                    } else if since == 0 {
                        s.done_since_ms.store(now_ms, Ordering::Relaxed);
                    } else if now_ms.saturating_sub(since) > DONE_STABLE_MS
                        // 通知侧的额外静默门槛（比 ✅ 图标的 3s 宽，见
                        // TOAST_QUIET_MS）：✅ 是给眼睛看的、错了刷新一下就好，
                        // 系统通知是打断式的，agent 回合中途的静默（等首个 token /
                        // 跑一条不出字的命令）必须挡住。
                        // OSC 7501 自报完成是可靠信号，不再要求屏幕静默 10s。
                        && (s.prog_state.load(Ordering::Relaxed) != 0
                            || toast_quiet_enough(
                                s.last_content_ms.load(Ordering::Relaxed),
                                now_ms,
                            ))

                        && s.out_bytes.load(Ordering::Relaxed) >= MIN_OUTPUT_BYTES
                        // 未查看门槛：启动即 viewed=true，闲置页签（无新输出轮）
                        // 不提醒；用户没交互过的真输出轮才弹（reader 在加载期后
                        // 每轮新内容复位 viewed，交互再置回）。消除「没任何输出
                        // 却弹」误报。
&& !s.has_been_viewed.load(Ordering::Relaxed)
                        && allow_toast(s, now_ms)
                        && !s.done_notified.swap(true, Ordering::Relaxed)
                        // 启动宽限期：刚启动的会话（含首轮输出）静默；
                        // done_notified 已置位，宽限期结束后不为这一轮补弹。
                        && now_ms.saturating_sub(s.started_ms.load(Ordering::Relaxed))
                            >= STARTUP_GRACE_MS
                    {
                        let title = s.title.clone();
                        Self::alert_finished(&title, "任务完成", toast_on, flash_on, self.titlebar_hwnd);
                    }
                } else {
                    // 离开完成态（新一轮输出/启动加载中/已退出）→ 清稳定计时并
                    // 复位 done_notified：每一轮完成都可再弹，防轰炸靠同页签 10s
                    // 节流（TOAST_MIN_INTERVAL_MS，含退出/完成共用一条限流）。
                    s.done_since_ms.store(0, Ordering::Relaxed);
                    s.done_notified.store(false, Ordering::Relaxed);
                }
            }
        }
    }

    fn update_exited(&mut self, ctx: &egui::Context) -> bool {
        let now_ms = crate::now_ms();
        let app_fg = crate::app_is_foreground(self.titlebar_hwnd, ctx.input(|i| i.focused));
        let (toast_on, flash_on) = (
            self.config.settings.notify_toast,
            self.config.settings.notify_flash,
        );
        let mut changed = false;
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            if let Tab::Session(s) = tab {
                if !s.exited.load(Ordering::Acquire) {
                    // exited 由 try_wait 权威判定（reader 不再自置，见 session.rs
                    // 读循环：瞬时读错曾被当退出置永久 ❌）。前台每帧收割；后台
                    // 每 BG_REAP_MS 一次——孙进程继承 ConPTY 句柄时管道不 EOF，
                    // reader 判不了退出，只能低频轮询进程状态。
                    let fg = s.foreground.load(Ordering::Relaxed);
                    if fg
                        || now_ms.saturating_sub(s.last_reap_ms.load(Ordering::Relaxed))
                            >= BG_REAP_MS
                    {
s.last_reap_ms.store(now_ms, Ordering::Relaxed);
                        // 退出码记下来：❌ 只说明 `exited` 置位，出处有三条
                        // （子进程真退出 / reader 撞 VT panic / 上层主动关会话），
                        // 原实现把 status 丢进 `_`，页签只给一个 ❌，事后无法
                        // 分辨是子进程自己退了还是我们杀的。诊断用，不影响判定。
                        let child_exited = s.child.as_deref_mut().is_some_and(|c| {
                            match c.try_wait() {
                                Ok(Some(status)) => {
                                    eprintln!(
                                        "[exit] tab={} dir={} cmd={} status={status:?}",
                                        s.title,
                                        s.dir,
                                        s.cmd
                                    );
                                    true
                                }
                                _ => false,
                            }
                        });
                        if child_exited {
                            s.exited.store(true, Ordering::Release);
                        }
                    }
                    if s.exited.load(Ordering::Acquire) {
                        changed = true;
                    }
                }
                // 运行结束提醒：不管谁先置位 exited 都只处理一次（notified 去重）。
                // 10s 节流放最前（不通过则每帧重试，不消耗 notified）；用户正盯着
                // 该页签（当前页签且本应用在前台）时不打扰；kill_in_background
                // 已提前置位 notified，程序化终止（重启/切命令/关闭）不弹。
                if s.exited.load(Ordering::Acquire)
                    && allow_toast(s, now_ms)
                    && !s.notified.swap(true, Ordering::Relaxed)
                    && !watched(i == self.current, app_fg)
                {
                    // 启动宽限期：创建后 10 秒内退出也静默（刚启动就崩/秒退
                    // 不打扰），notified 已置位因此宽限期后也不会补弹。
                    if s.out_bytes.load(Ordering::Relaxed) >= MIN_OUTPUT_BYTES
                        && now_ms.saturating_sub(s.started_ms.load(Ordering::Relaxed))
                            >= STARTUP_GRACE_MS
                    {
        // 借用分离：s 还被 iter_mut 借着，先把标题拷出来再调。
                        let title = s.title.clone();
                        Self::alert_finished(&title, "运行结束", toast_on, flash_on, self.titlebar_hwnd);
                    }
                }
            }
        }
        changed
    }

    /// 一条「结束」提醒的唯一出口：按设置决定发系统 toast / 闪任务栏 / 都不做。
    /// 两个开关都关时只剩页签 ✅ 图标——本函数什么也不发。
    /// 写成自由函数（不取 &self）：调用点都握着 `self.tabs` 的可变借用，
    /// 再借 &self 会撞 borrow checker。
    /// toast 要拉一个 PowerShell 进程（还要先注册 AUMID），所以注册只在开着
    /// 的时候做一次；关掉通知时这行零开销。
    fn alert_finished(title: &str, heading: &str, toast: bool, flash: bool, hwnd: isize) {
        if toast {
            // PowerShell 冷启动 100~300ms（首次还要先注册 AUMID 再起第二个进程）：
            // 直接在 UI 线程上等它 = 整窗消息循环被按死这么久 —— 表现就是「界面
            // 卡一下」，而 Windows 的悬停激活/timer 消息也在这期间排队（鼠标移入
            // 激活窗口迟滞）。丢到后台线程，UI 线程只负责记事件。
            let title = title.to_string();
            let heading = heading.to_string();
            std::thread::spawn(move || {
                crate::ensure_toast_registered();
                crate::notify_run_finished(&title, &heading);
            });
        }
        if flash {
            crate::flash_taskbar(hwnd);
        }
    }

    fn commit_input(&mut self, dialog: InputDialog) {
        match dialog {
            InputDialog::AddProject { name, path } => {
                let mut name = name.trim().to_string();
                let path = path.trim().to_string();
                if path.is_empty() {
                    self.status = Some("请选择或输入项目路径".to_string());
                    self.input = Some(InputDialog::AddProject {
                        name,
                        path,
                    });
                    return;
                }
                if name.is_empty() {
                    // 名称留空时，默认用路径的最后一段作为项目名。
                    let fallback = Path::new(path.trim_end_matches(['/', '\\']))
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| path.clone());
                    name = fallback;
                }
                self.config.projects.push(config::Project { name, path, hidden: false });
                self.selected_project = self.config.projects.len() - 1;
                self.input = None;
                self.save_config("已添加项目".to_string());
            }
            InputDialog::Rename { value } => {
                let value = value.trim().to_string();
                if let Some(p) = self.config.projects.get_mut(self.selected_project) {
                    p.name = value;
                }
                self.input = None;
                self.save_config("已重命名".to_string());
            }
            InputDialog::EditPath { value } => {
                let value = value.trim().to_string();
                if let Some(p) = self.config.projects.get_mut(self.selected_project) {
                    p.path = value;
                }
                self.input = None;
                self.save_config("已修改路径".to_string());
            }
        }
    }

    fn open_rename(&mut self) {
        let Some(p) = self.config.projects.get(self.selected_project) else {
            self.status = Some("请先选择一个项目".to_string());
            return;
        };
        self.input = Some(InputDialog::Rename {
            value: p.name.clone(),
        });
    }

    fn open_edit_path(&mut self) {
        let Some(p) = self.config.projects.get(self.selected_project) else {
            self.status = Some("请先选择一个项目".to_string());
            return;
        };
        self.input = Some(InputDialog::EditPath {
            value: p.path.clone(),
        });
    }

    fn request_delete(&mut self) {
        let Some(p) = self.config.projects.get(self.selected_project) else {
            self.status = Some("请先选择一个项目".to_string());
            return;
        };
        self.confirm = Some(ConfirmDialog::DeleteProject {
            index: self.selected_project,
            name: p.name.clone(),
        });
    }

    fn confirm_delete(&mut self, index: usize) {
        if index < self.config.projects.len() {
            self.config.projects.remove(index);
            if self.selected_project >= self.config.projects.len() {
                self.selected_project = self.config.projects.len().saturating_sub(1);
            }
            self.save_config("已删除项目".to_string());
        }
    }

    fn shutdown(&mut self) {
        for tab in self.tabs.iter_mut() {
            if let Tab::Session(s) = tab {
                s.kill_in_background();
            }
        }
    }

    // ---- 渲染 ----

    /// 页签块底色：选中 → 实底高亮，悬停 → 半透明浅染，否则透明。
    /// 深色模式下用**深蓝**实底（浅色模式的选中色是 `from_gray(176)`，那是浅灰块，
    /// 搬到深色面板上刺眼）：原选的 `rgb(42,44,52)` 与面板底色（egui Dark 的
    /// `panel_fill` ≈ rgb(32,32,32)）只差十级灰，用户反馈「深色状态下激活页签
    /// 颜色不明显」。改成蓝调深底（明度/色相都拉开了）+ 下边线（见 tab_accent），
    /// 两个信号叠加才算真正「一眼看出当前在哪个页签」。
    fn tab_bg(sel_fill: Color32, selected: bool, hovered: bool, dark: bool) -> Color32 {
        if dark {
            if selected {
                Color32::from_rgb(41, 66, 104)    // 选中：深蓝实底
            } else if hovered {
                Color32::from_rgb(58, 60, 70)    // 悬停：中性浅一档
            } else {
                Color32::TRANSPARENT
            }
        } else {
            if selected {
                sel_fill
            } else if hovered {
                Color32::from_rgba_unmultiplied(sel_fill.r(), sel_fill.g(), sel_fill.b(), 60)
            } else {
                Color32::TRANSPARENT
            }
        }
    }

    /// 选中页签的强调下边线颜色（`block` 是 `tab_bg` 那块色块的矩形）。
    ///
    /// 只在深色模式画：深色下底色再深，选中与否的差异仍偏「色相」而非「明度」，
    /// 再压一条 2px 高亮边（VS Code / 浏览器那种 active tab 底线），选中态在任何
    /// 缩放与背景色下都认得出来。浅色模式的选中块本来就是浅灰满块（明度差极大），
    /// 再加底线只是噪声，不画。选不中时返回 None（调用方跳过）。
    fn tab_accent(dark: bool, selected: bool, block: egui::Rect) -> Option<egui::Shape> {
        if !dark || !selected {
            return None;
        }
        const H: f32 = 2.0;
        // 两端各留 8px：极窄页签（将来做图标页签）也不让 rect 反转。
        let inset = 8.0f32.min(block.width() / 3.0);
        Some(egui::Shape::rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(block.left() + inset, block.bottom() - H),
                egui::pos2(block.right() - inset, block.bottom()),
            ),
            1.0,
            Color32::from_rgb(116, 170, 255),
        ))
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        let dark = self.effective_dark();
        let mut actions: Vec<TabAction> = Vec::new();
        let sel_fill = ui.visuals().selection.bg_fill;
        // 页签栏 / 原生标题栏上的滚轮 = 切页（含首页），一格一步。用原始档位
        // 而非平滑位移，免得一次拨轮被摊到几十帧后连跳多个页签。标题栏不在
        // egui 客户区里，命中由 raw_input_hook 的 WM_NCHITTEST 补上。清掉平滑量，
        // 首页项目列表不再跟着滚；终端矩形不含这一行，不会同时消费同一份输入。
        let bar_rect = ui.max_rect();
        let steps = tab_wheel_steps(self.wheel);
        if steps != 0 && (ui.rect_contains_pointer(bar_rect) || self.title_wheel_hit) {
            ui.input_mut(|i| i.smooth_scroll_delta = egui::Vec2::ZERO);
            if let Some(next) = tab_wheel_target(&self.tabs, self.current, steps) {
                actions.push(TabAction::Activate(next));
            }
        }

        // 布局内边距保持紧凑（页签间距小）；背景色块比布局框大：左右各 5px、
        // 上下各 2px（见下方 rect.expand2），色块视觉上
        // 更饱满，但不撑大页签间距。
        let tab_margin = egui::Margin { left: 2, right: 2, top: 2, bottom: 2 };
        // 各会话页签当前帧的矩形（索引 → rect），拖动落位时用来定位插入点。
        let mut tab_rects: Vec<(usize, egui::Rect)> = Vec::new();
        let mut drag_index: Option<usize> = None;

        // 字体度量整帧一次（原实现每个页签内部做三次全量排版测宽）：
        // 图标槽与 × 的宽度对所有页签相同；标题宽度按字符串缓存，标题
        // 不变时零排版成本。
// 图标槽与 × 的宽度对所有页签相同，且与标题无关：字体没变就不重排。
        let tab_font = egui::TextStyle::Body.resolve(ui.style());
        let (slot_w, close_w) = match self.tab_metrics {
            Some((ref f, a, b)) if *f == tab_font => (a, b),
            _ => {
                let (a, b) = ui.ctx().fonts_mut(|f| {
                    (
                        f.layout_no_wrap("🔄".to_string(), tab_font.clone(), Color32::TRANSPARENT)
                            .size()
                            .x,
                        f.layout_no_wrap("×".to_string(), tab_font.clone(), Color32::TRANSPARENT)
                            .size()
                            .x,
                    )
                });
                self.tab_metrics = Some((tab_font.clone(), a, b));
                (a, b)
            }
        };

        ui.horizontal(|ui| {
            // 首页固定最左：不可拖动、不可关闭。
            if let Some(Tab::Home) = self.tabs.first() {
                let selected = self.current == 0;
                // 先占一个 Noop 位置，内容画完后 set 成底色 → 色块盖在面板上、垫在文字后。
                let bg_idx = ui.painter().add(egui::Shape::Noop);
                let resp = egui::Frame::new()
                    .corner_radius(4.0)
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(tab_margin)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new("🏠 首页").strong())
                                .selectable(false),
                        )
                    });
                let rect = resp.response.rect;
                // 交互层注册在内容之后：单击切回首页。出于一致性与可读性，
                // 不用 Label 自带的 sense——其点击不会反映到 Frame 的 response 上
                // （egui 里 Frame 的 response 是另一块无点击感的控件）。
                // 只感 click、不感 drag：首页固定最左，不可拖动、不可关闭。
                let hit = ui.interact(rect, egui::Id::new("home_tab"), egui::Sense::click());
                // 只认指针点击（clicked_by 而非 clicked）：egui 把「控件持有键盘
                // 焦点 + Enter/Space」也算一次点击，页签栏不是键盘可达控件（切页
                // 走点击 / Ctrl+Tab），让回车误切页就是 bug。详见 tab_focus.rs。
                if hit.clicked_by(egui::PointerButton::Primary) && !selected {
                    actions.push(TabAction::Activate(0));
                }
                let hovering = !selected
                    && ui.ctx().pointer_interact_pos().is_some_and(|p| rect.contains(p));
                let bg = Self::tab_bg(sel_fill, selected, hovering, dark);
                let block = rect.expand2(egui::vec2(5.0, 2.0));
                ui.painter().set(bg_idx, egui::Shape::rect_filled(block, 0.0, bg));
                if let Some(accent) = Self::tab_accent(dark, selected, block) {
                    ui.painter().add(accent);
                }
            }


            // 首页常驻左侧，会话页签都在这段里滚；首页**页面**上的滚轮也不归它
            // （判定靠指针是否落在本行矩形内）。不需要真的用 ScrollArea：它靠
            // 「测量一遍 + 裁剪重画一遍」实现，而本函数每帧都在收集点击动作/
            // 拖动源，两遍会重复执行副作用；它还自带一条滚动条，页签栏这么窄
            // 一行，没必要占地方。
            // 这里改成：按量出来的宽度把布局起点左移 off，再按视口裁剪。
            let avail = ui.available_rect_before_wrap();
            let full_w = avail.width().max(0.0);
            let geom = self.strip_geom_for_frame(
                ui,
                tab_font.clone(),
                StripMetrics {
                    slot_w,
                    close_w,
                    min_width: ui.text_style_height(&egui::TextStyle::Body) * 4.0,
                    gap: ui.spacing().item_spacing.x + TAB_GAP,
pad: tab_margin.left as f32 + tab_margin.right as f32,
                },
            );
            // ── 两端滚动按钮的**槽位**（不是叠加层）──
            // 页签放不下时，在 avail 左右各扣一个按钮宽当「预���位」：视口从左按钮
            // 右侧开始，于是页签正文永远不会被按钮遮住（旧实现把箭头 + 渐变底衬
            // 压在视口上缘，正好吃掉被切掉的半截页签）。槽位算出后**固定不变**：
            // 滚到头时那一端只是变灰，不缩回去，否则页签会在指针底下跳。
            let btn_reserve = strip_btn_reserve(full_w, geom.content_w);
            let view_w = (full_w - btn_reserve).max(0.0);
            let view = egui::Rect::from_min_size(
                egui::pos2(avail.left() + btn_reserve * 0.5, avail.min.y),
                egui::vec2(view_w, avail.height()),
            );
            let btn_left = egui::Rect::from_min_size(
                avail.left_top(),
                egui::vec2(TAB_SCROLL_BTN_W, avail.height()),
            );
            let btn_right = egui::Rect::from_min_max(
                egui::pos2(avail.right() - TAB_SCROLL_BTN_W, avail.top()),
                avail.right_bottom(),
            );
            // 重新武装跟随：切页（点击 / 滚轮 / Ctrl+Tab / 新建 / 关闭 / 恢复 /
            // 拖动重排）靠比对 current 与上次武装时的下标；窗口改宽改窄也要重新
            // 跟随，否则当前页签会被挤没。
            if self.current != self.tab_scroll_follow_at || view_w != self.tab_scroll_view_w {
                self.tab_scroll_follow = true;
                self.tab_scroll_follow_at = self.current;
                self.tab_scroll_view_w = view_w;
            }
            // 滚轮已改为切页（见函数开头）；横向偏移只由两端按钮驱动，
            // 切页后这里重新武装跟随，把新页签带回视野。
            let active_span = geom
                .spans
                .iter()
                .find(|(i, _, _)| *i == self.current)
                .map(|(_, x, w)| (*x, *w));
            let (off, follow) = strip_offset(
                self.tab_scroll_x,
                0.0,
                self.tab_scroll_follow,
                view_w,
                geom.content_w,
                active_span,
            );
            self.tab_scroll_x = off;
            self.tab_scroll_follow = follow;

            // ── 画两端滚动按钮（槽位已预留，视口外侧，不挡页签）──
            // 画在页签**之前**：不叠加就没有「底衬要盖住页签」那层需要，按钮与页签
            // 的矩形互不相交，命中也不会互相抢（egui 取最后注册的那个，之前是靠
            // 「箭头后画所以抢到页签的点击」才实现的）。

            // 必须用外层 ui（不是下面那个 clip 到 view 的 shadow child）：按钮在视口
            // 之外，child 的裁剪矩形会把它们整个剪掉。
            if btn_reserve > 0.0 {
                let (can_l, can_r) = strip_arrows(off, view_w, geom.content_w);
                let mut btn: Option<bool> = None; // true = 点左端
                if strip_scroll_btn(ui, btn_left, true, can_l) {
                    btn = Some(true);
                }
                if strip_scroll_btn(ui, btn_right, false, can_r) {
                    btn = Some(false);
                }
                if let Some(left) = btn {
                    self.tab_scroll_x =
                        strip_arrow_scroll(off, view_w, geom.content_w, left);
                    // 与拨滚轮同一条规矩：用户自己在看别的页签，别把镜头抢回当前
                    // 页签（否则点一下就弹回去，按钮等于没用）。
                    self.tab_scroll_follow = false;
                }
            }
            let content_rect = egui::Rect::from_min_max(
                egui::pos2(view.left() - off, view.top()),
                egui::pos2(
                    view.left() - off + geom.content_w.max(view_w),
                    view.bottom(),
                ),
            );
            // 影子 `ui`：布局仍在内容坐标系里排（页签定位继续由 egui 负责），
            // 只是起点左移了 off，并按视口裁剪。下面循环体一个字都不用改。
            let mut ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("tab_strip")
                    .max_rect(content_rect)
.layout(
                        egui::Layout::left_to_right(egui::Align::Center)
                            .with_cross_align(egui::Align::Center),
                    ),
            );
            ui.set_clip_rect(view);

            for (i, tab) in self.tabs.iter().enumerate().skip(1) {
                if let Tab::Session(s) = tab {
                    ui.add_space(TAB_GAP);
// 状态图标：固定宽度单字符。
                    let now_ms = crate::now_ms();
// ── 状态判定：仅凭屏幕可见格的变化 ──
                    // reader 逐块比对可见格快照（见 session.rs MIN_CONTENT_CELLS）：
                    // 成规模变化 ≤3s → 🔄，停了 ≥3s → ✅/空；整屏重画同样的字、
                    // 秒表时钟的小刷新、滚轮/输入回显都不算内容（滚动只改视口）。
                    // 判定只看终端输出，没有「用户驱动例外」。
                    // 状态快照：最快 1s 重算一次（STATE_CHECK_MS），退出/加载/
                    // 新实质内容这三类事件不等门限（见 state_due）。
// 状态快照由 logic() 的 update_done_states 每帧统一刷新（含 1s 门限）；
// 渲染路径只读，不再重复计算/写原子。
let icon = tab_icon_from_snap(
                        s,
                        s.has_been_viewed.load(Ordering::Relaxed),
                        now_ms,
                        self.config.settings.done_quiet_ms,
                    );
                    let title = s.title.clone();
                    let selected = self.current == i;
                    let dir_key = s.dir.as_str();
                    // 「执行完成」通知状态机已挪入 logic()（update_done_states）：
                    // 渲染路径只算图标、只读状态，不再产生副作用。
                    // 本页签当前启动命令（切换菜单里勾选当前项）。
                    let tab_cmd = s.cmd.clone();
                    // 刚拖起的帧里画底色需要 Noop 在内容之前插入，所以先占位。
                    let bg_idx = ui.painter().add(egui::Shape::Noop);
                    // 整块交互：一个 Sense::click_and_drag 控件同时承担 单击（激活/关闭）
                    // 与 按住拖动（重排）。不用 dnd_drag_source：其内部容器的 dragged 标志
                    // 读取不可靠（egui 0.36 压测见 tests/tab_click.rs），会把点击和拖动都
                    // 搅在一起，还自带 Grab 光标；click_and_drag 由 egui 延迟判定拖动
                    // （指针过了阈值才算拖动），纯点击天然保留，光标也不再变
                    // 成拖拽手势。
                    let (close_rect, frame_resp) = egui::Frame::new()
                        .corner_radius(4.0)
                        .fill(Color32::TRANSPARENT)
.inner_margin(tab_margin)
                        .show(&mut ui, |ui| {
                            ui.spacing_mut().item_spacing.x = TAB_GAP;
                            // 最小宽度≈四个汉字（汉字宽度≈字号）：短标题（如单字项目名）
                            // 不至于把页签缩成一小条，文字与 × 挤在一起、点选/拖拽目标过小。
                            let min_width =
                                ui.text_style_height(&egui::TextStyle::Body) * 4.0;
                            // 关闭按钮用 ×（U+00D7），与正文同字体、不抢眼。
                            //
                            // ❗ 字形本身不大，命中率靠两件事：× 前面**必须留一个空格**
                            // （见下面 pad_m 那段说明），以及帧内的命中判定用围绕 ×
                            // 放大过的 close_rect（不是字形 rect），这样点在 × 边缘/
                            // 前后几个像素也算关闭——「点了没反应」比「误关一个页签」
                            // 更烦人，何况误关只是重开。
                            //
                            // 点击判定靠帧内对该矩形做命中检查（见下方 clicked 分支）。
                            // egui 横向布局无 flex：先量出标题与关闭按钮的实际宽度，标题在槽内
                            // 居中、关闭按钮右对齐——把差额拆成“标题左侧垫白”和“标题/关闭
                            // 按钮之间垫白”两部分，等式让标题中心落在槽中心；差额小到撑不开
                            // 中间空隙时全垫在左侧，正文与关闭按钮紧邻（与自然宽标题行为一致）。
                            // slot_w/close_w 整帧已量好；title_w 走缓存（标题不变不排版）。
                            let title_w = *self.title_width_cache.entry(title.clone()).or_insert_with(|| {
                                ui.ctx().fonts_mut(|f| {
                                    f.layout_no_wrap(title.clone(), tab_font.clone(), Color32::TRANSPARENT)
                                        .size()
                                        .x
                                })
                            });
                            let s = TAB_GAP;
                            let icon_title_w = slot_w + s + title_w;
                            // 关闭按钮前面那个空格：**命中率的一部分**，不是排版。
                            // 紧贴标题时「标题最后一个字」与「关闭」
                            // 只隔 s(4px)，想点关闭很容易先点到标题（=切页）；反过来想
                            // 点标题也容易误关。垫一个空格（≈4px，且本来就该有的呼吸
                            // 间距）让两者分开，配合下面放大过的 close_rect，边上一两个
                            // 像素也算命中。
                            let close_gap = s;
                            let slack =
                                (min_width - icon_title_w - close_gap - close_w).max(0.0);
                            let (pad_l, pad_m) = if slack > 0.0 && slack >= close_w + close_gap {
                                // 左右空隙对等：pad_l = pad_m + close_gap + close_w → 标题居中。
                                ((slack + close_w + close_gap) / 2.0, (slack - close_w - close_gap) / 2.0)
                            } else if slack > 0.0 {
                                (slack, 0.0)
                            } else {
                                (0.0, 0.0)
                            };
                            if pad_l > 0.0 {
                                ui.add_space(pad_l);
                            }
                            // 状态图标槽：恒定 slot_w 宽度，无图标时渲染透明占位。
                            let row_h = ui.text_style_height(&egui::TextStyle::Body);
                            if let Some(c) = icon {
                                ui.add_sized(
                                    egui::vec2(slot_w, row_h),
                                    egui::Label::new(RichText::new(c.to_string()).strong())
                                        .selectable(false),
                                );
                            } else {
                                ui.add_sized(
                                    egui::vec2(slot_w, row_h),
                                    egui::Label::new(" ").selectable(false),
                                );
                            }
                            // 标题按借用传入，不再每帧 clone 两份 String。
                            ui.add(
                                if selected {
                                    egui::Label::new(RichText::new(title.as_str()).strong())
                                } else {
                                    egui::Label::new(RichText::new(title.as_str()))
                                }
                                // 页签文字不参与文本选择（egui 默认可选中，会在悬停/按下时
                                // 强制 Text 光标覆盖我们设置的小手，见 label selection 插件
                                // 的 on_end_pass），一并关掉。
                                .selectable(false),
                            );
                            if pad_m > 0.0 {
                                ui.add_space(pad_m);
                            }
                            // ❗ 关闭按钮前**固定垫一个空格**：不能只靠上面算出来的
                            // pad_m（标题够宽时 slack=0，pad_m 也是 0，× 就贴在标题
                            // 最后一个字上）。这一格同时是「× 的左边距」与「命中区」
                            // 的左半边，见下面 close_rect 的放大。
                            ui.add_space(CLOSE_GAP);
                            (
                                ui.add(egui::Label::new(CLOSE_GLYPH).selectable(false)).rect,
                                ui.response(),
                            )
                        })
.inner;
                    let rect = frame_resp.rect;
                    // ── 关闭按钮的命中矩形：比 × 字形**大一圈** ──
                    // 只命中字形本身时的实况：× 只有一行字那么高（~14px），点在上沿/
                    // 下沿几个像素就落到页签上变成「切页」，看着就是「点了 × 没反应」。
                    // 往上下各撑大半个行高、往左右各撑一点（左边连同上面那个空格），
                    // 于是整块页签右下角都算关闭——不越出页签本身，相邻页签不会被抢走。
                    let close_rect = close_rect.expand2(egui::vec2(
                        CLOSE_HIT_PAD_X,
                        CLOSE_HIT_PAD_Y,
                    )).intersect(rect);
                    // 滚出可见区的页签：整段跳过（绘制本来就被裁掉，但**交互不会**——
                    // 不跳过就变成点右侧空白处命中一个看不见的页签）。
                    if !view.intersects(rect) {
                        continue;
                    }
                    // 交互层注册在内容之后（更上层），点击/拖动都落在它身上。
                    let resp = ui.interact(
                        rect,
                        egui::Id::new(("session_tab", i, dir_key)),
                        egui::Sense::click_and_drag(),
                    );
                    if resp.dragged() {
                        drag_index = Some(i);
                    }
                    // 只认指针点击：键盘（Enter/Space）落在页签上不切页也不关页，
                    // 否则终端里一次误落的回车就能把当前页签切走/关掉。
                    let pos = ui.ctx().pointer_interact_pos();
                    let on_close = pos.is_some_and(|p| close_rect.contains(p));
                    // 双击 / 三击（egui 把它们都算进 double_clicked）不重复触发：
                    // 第二次点击若当普通单击处理，会连开两个资源管理器（或连关两个页签）。
                    let multi = resp.double_clicked_by(egui::PointerButton::Primary);
                    if resp.clicked_by(egui::PointerButton::Primary) {
                        // 指针按在 × 上 —— 关闭；别的区域双击 —— 在资源管理器打开目录；
                        // 单击 —— 激活。即便已激活也推送 Activate，让「输出结束」对号
                        // 在点击当前页签时也能被清除。
                        if on_close {
                            if !multi {
                                actions.push(TabAction::Close(i));
                            }
                        } else if multi {
                            actions.push(TabAction::OpenDir(i));
                        } else {
                            actions.push(TabAction::Activate(i));
                        }
                    }
                    // 右键页签弹出菜单：打开目录 / 在 VSCode 打开 / 复制页签
                    // （整块右键都响应）。
                    resp.context_menu(|ui| {
                        if ui
                            .button("📂 打开目录")
                            .on_hover_text("在资源管理器中打开该会话目录")
                            .clicked()
                        {
                            actions.push(TabAction::OpenDir(i));
                            ui.close();
                        }
                        if ui
                            .button("⌨ 在 VSCode 打开")
                            .on_hover_text("用 VS Code 打开该会话目录（需安装 code 命令并加入 PATH）")
                            .clicked()
                        {
                            actions.push(TabAction::OpenVSCode(i));
                            ui.close();
                        }
                        if ui
                            .button("🔄 重新启动")
                            .on_hover_text("结束当前会话并重新启动该页签")
                            .clicked()
                        {
                            actions.push(TabAction::Restart(i));
                            ui.close();
                        }
                        ui.separator();
                        ui.menu_button("🗙 关闭页签", |ui| {
                            ui.set_min_width(200.0);
                            if ui
                                .button("关闭全部（默认）")
                                .on_hover_text("关闭所有会话页签，首页保留")
                                .clicked()
                            {
                                actions.push(TabAction::CloseAll);
                                ui.close();
                            }
                            if ui
                                .button("关闭左侧所有")
                                .on_hover_text("关闭该页签左边的所有会话页签，不含该页签")
                                .clicked()
                            {
                                actions.push(TabAction::CloseLeft(i));
                                ui.close();
                            }
                            if ui
                                .button("关闭右侧所有")
                                .on_hover_text("关闭该页签右边的所有会话页签，不含该页签")
                                .clicked()
                            {
                                actions.push(TabAction::CloseRight(i));
                                ui.close();
                            }
                        });
                        ui.separator();
                        // 切换该页签的启动命令：在设置里配置的 TUI 命令列表中选一个，
                        // 选完立即用新命令重启本页签（保持目录与页签位置）。
                        if self.config.settings.tui_commands.is_empty() {
                            ui.add_enabled(
                                false,
                                egui::Button::new("🔧 切换启动命令（无可用命令，请在设置中添加）"),
                            );
                        } else {
                            ui.menu_button("🔧 切换启动命令", |ui| {
                                ui.set_min_width(180.0);
                                for cmd in &self.config.settings.tui_commands {
                                    let cur = cmd.trim() == tab_cmd.trim();
                                    if cur {
                                        ui.label(
                                            RichText::new(format!("✅ {cmd}")).weak(),
                                        );
                                    } else if ui
                                        .button(cmd.clone())
                                        .on_hover_text("用此命令重新启动当前页签（会话内容会清空）")
                                        .clicked()
                                    {
                                        actions.push(TabAction::SwitchCommand(i, cmd.clone()));
                                        ui.close();
                                    }
                                }
                            });
                        }
                        ui.separator();
                        if ui
                            .button("📋 复制页签")
                            .on_hover_text("用相同的目录与启动命令再开一个独立页签")
                            .clicked()
                        {
                            actions.push(TabAction::Duplicate(i));
                            ui.close();
                        }
                    });
                    // × 上悬停 → 小手（其余区域保持普通箭头，暗示可点/可拖）。
                    if resp.hovered()
                        && ui
                            .ctx()
                            .pointer_interact_pos()
                            .is_some_and(|p| close_rect.contains(p))
                    {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let hovering = !selected
                        && drag_index.is_none()
                        && ui.ctx().pointer_interact_pos().is_some_and(|p| rect.contains(p));
                    let bg = Self::tab_bg(sel_fill, selected, hovering, dark);
                    let block = rect.expand2(egui::vec2(5.0, 2.0));
                    ui.painter().set(bg_idx, egui::Shape::rect_filled(block, 0.0, bg));
                    if let Some(accent) = Self::tab_accent(dark, selected, block) {
                        ui.painter().add(accent);
                    }
                    tab_rects.push((i, rect));
} else if let Tab::Placeholder { title } = tab {
                    // ── 重启/切换命令占位页签：保持位置与标题可见，不可拖动/关闭。
                    ui.add_space(TAB_GAP);
                    let frame_resp = egui::Frame::new()
                        .corner_radius(4.0)
                        .fill(Color32::TRANSPARENT)
.inner_margin(tab_margin)
                        .show(&mut ui, |ui| {
                            ui.spacing_mut().item_spacing.x = TAB_GAP;
                            let min_width = ui.text_style_height(&egui::TextStyle::Body) * 4.0;
                            let title_w = *self
                                .title_width_cache
                                .entry(title.clone())
                                .or_insert_with(|| {
                                    ui.ctx().fonts_mut(|f| {
                                        f.layout_no_wrap(
                                            title.clone(),
                                            tab_font.clone(),
                                            Color32::TRANSPARENT,
                                        )
                                        .size()
                                        .x
                                    })
                                });
let s = TAB_GAP;
                            let icon_title_w = slot_w + s + title_w;
                            let slack = (min_width - icon_title_w - s).max(0.0);
                            let pad_l = if slack > 0.0 { slack } else { 0.0 };
                            if pad_l > 0.0 {
                                ui.add_space(pad_l);
                            }
                            let row_h = ui.text_style_height(&egui::TextStyle::Body);
                            // 重启中：旋转箭头 + 标题。
                            ui.add_sized(
                                egui::vec2(slot_w, row_h),
                                egui::Label::new(RichText::new("🔄").strong())
                                    .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(RichText::new(title.as_str()).weak())
                                    .selectable(false),
                            );
                            ui.response()
                        })
.inner;
                    let rect = frame_resp.rect;
                    if !view.intersects(rect) {
                        continue;
                    }
                    // 占位页签不响应点击/拖拽：只展示，防止拖动后位置错乱。
                    tab_rects.push((i, rect));
                }
            }
        });

        // 拖动状态跨帧保存在 self.drag_tab：拖动中的每一帧刷新源索引，
        // 松手帧（dragged() 已变 false）靠它仍拿得到 from。
        if let Some(i) = drag_index {
            self.drag_tab = Some(i);
        }
        if let Some(from) = self.drag_tab {
            let pointer = ui.ctx().pointer_interact_pos();
            // 悬停目标：指针所在页签的左半 → 插到它前面，右半 → 后面。
            let mut target: Option<(usize, f32)> = None;
            if let Some(pos) = pointer {
                for (i, rect) in &tab_rects {
                    if rect.contains(pos) {
                        let bx = if pos.x < rect.center().x {
                            rect.left()
                        } else {
                            rect.right()
                        };
                        target = Some((*i, bx));
                        break;
                    }
                }
            }
            // 插入指示条：从页签栏顶部画到底部的细竖线。
            if let Some((_, bx)) = target {
                let area = ui.max_rect();
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(bx - 1.0, area.top()),
                        egui::pos2(bx + 1.0, area.bottom()),
                    ),
                    0.0,
                    sel_fill,
                );
            }
            if ui.input(|i| i.pointer.any_released()) {
                self.drag_tab = None;
                if let Some((hov, _)) = target {
                    let p = match pointer.and_then(|pos| {
                        tab_rects
                            .iter()
                            .find(|(ii, _)| *ii == hov)
                            .map(|(_, r)| (pos, *r))
                    }) {
                        Some((pos, r)) => {
                            if pos.x < r.center().x {
                                hov
                            } else {
                                hov + 1
                            }
                        }
                        None => hov,
                    };
                    self.move_tab(from, p);
                    self.status = Some("已调整页签顺序".to_string());
                }
            }
        }

        for action in actions {
            match action {
                TabAction::Activate(i) => {
                    // 点击页签 → 视为已看过：清 ✅ + 抑制「任务完成」通知。
                    if let Some(Tab::Session(s)) = self.tabs.get_mut(i) {
                        s.has_been_viewed.store(true, Ordering::Relaxed);
                    }
                    self.current = i;
                    self.refresh_focus();
                }
                // x / 关闭菜单 / 重启 / 切换命令：运行中确认，空闲直接执行。
                TabAction::Close(i) => {
                    self.request_tab_op(TabOp::CloseOne, i)
                }
                TabAction::CloseAll => self.request_tab_op(TabOp::CloseMany(CloseScope::All), 0),
                TabAction::CloseLeft(i) => {
                    self.request_tab_op(TabOp::CloseMany(CloseScope::Left), i)
                }
                TabAction::CloseRight(i) => {
                    self.request_tab_op(TabOp::CloseMany(CloseScope::Right), i)
                }
                TabAction::OpenDir(i) => {
                    if let Some(Tab::Session(s)) = self.tabs.get(i) {
                        let dir = s.dir.clone();
                        if Path::new(&dir).is_dir() {
                            self.open_explorer(&dir);
                        } else {
                            self.status = Some(format!("目录不存在: {dir}"));
                        }
                    }
                }
                TabAction::OpenVSCode(i) => {
                    if let Some(Tab::Session(s)) = self.tabs.get(i) {
                        let dir = s.dir.clone();
                        if Path::new(&dir).is_dir() {
                            self.open_in_vscode(&dir);
                        } else {
                            self.status = Some(format!("目录不存在: {dir}"));
                        }
                    }
                }
                TabAction::Duplicate(i) => self.duplicate_tab(i),
                TabAction::SwitchCommand(i, cmd) => self.request_tab_op(TabOp::SwitchCommand(cmd), i),
                TabAction::Restart(i) => self.request_tab_op(TabOp::Restart, i),
            }
        }
    }

    /// 复制页签：用同一目录与同一启动命令再开一个独立会话（不复制原会话内容/进程）。
    /// 标题加「(2)」「(3)」后缀区分，避免同名页签在重启/关闭确认时按标题互相认错；
    /// 新页签插在原页签右侧，并沿用 pending_relaunch 的异步 spawn 路径（按精确终端尺寸启动）。
    fn duplicate_tab(&mut self, idx: usize) {
        if idx == 0 || idx >= self.tabs.len() {
            return;
        }
        let Some(Tab::Session(s)) = self.tabs.get(idx) else { return };
        let dir = s.dir.clone();
        let cmd = s.cmd.clone();
        let base_title = s.title.clone();
        if !Path::new(&dir).is_dir() {
            self.status = Some(format!("目录不存在，无法复制页签: {dir}"));
            return;
        }
        let mut n = 2;
        let mut title = format!("{base_title} ({n})");
        while self.tabs.iter().any(|t| match t {
            Tab::Session(s) => s.title == title,
            Tab::Placeholder { title: t } => t == &title,
            Tab::Home => false,
        }) {
            n += 1;
            title = format!("{base_title} ({n})");
        }
        let insert_at = (idx + 1).min(self.tabs.len());
        self.tabs.insert(insert_at, Tab::Placeholder { title: title.clone() });
        self.current = insert_at;
        self.term_focused = true;
        self.refresh_focus();
        // 走 pending_relaunch（带 tab_index）：这样即使复制期间用户在别的页签上
        // 又触发了重启/切换命令，新会话也能按标题精确填回自己那块 Placeholder，
        // 不会被普通 pending_launch 的 push 顶到末尾、留下幽灵占位页签。
        self.pending_relaunch.push(PendingRelaunch {
            tab_index: insert_at,
            title,
            dir,
            cmd,
        });
        self.status = Some("正在复制页签...".to_string());
    }

    fn restart_tab(&mut self, idx: usize) {
        if idx == 0 || idx >= self.tabs.len() {
            return;
        }
        let Some(Tab::Session(s)) = self.tabs.get_mut(idx) else { return };
        let dir = s.dir.clone();
        let title = s.title.clone();
        let cmd = s.cmd.clone();
        // 将 child 和 master 都移到后台线程异步清理，
        // 避免 Child::drop / MasterPty::drop 阻塞 UI 线程。
        s.kill_in_background();
        // 用 Placeholder 替换而非 remove：保持页签位置不变，
        // 防止重启期间页签消失再出现的闪烁。
        self.tabs[idx] = Tab::Placeholder { title: title.clone() };
        self.refresh_focus();
        self.pending_relaunch.push(PendingRelaunch {
            tab_index: idx,
            title,
            dir,
            cmd,
        });
        self.status = Some("正在重新启动...".to_string());
    }

    /// 格式化字节数为人类可读字符串（KB/MB）。
    fn format_bytes(bytes: u64) -> String {
        if bytes < 1024 {
            format!("{bytes} B")
        } else if bytes < 1024 * 1024 {
            format!("{:.1} KB", bytes as f64 / 1024.0)
        } else {
            format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
        }
    }

    /// 下载进度文本（总数未知时只报已下载字节）。自更新与工具安装共用一份格式，
    /// 两处进度不会各写各的。
    fn progress_text(downloaded: u64, total: u64) -> String {
        if total > 0 {
            format!(
                "{:.1}% ({}/{})",
                downloaded as f64 / total as f64 * 100.0,
                Self::format_bytes(downloaded),
                Self::format_bytes(total)
            )
        } else if downloaded > 0 {
            format!("已下载 {}", Self::format_bytes(downloaded))
        } else {
            "连接中…".to_string()
        }
    }

    /// 通知所有会话当前主题：更新应答器用的标志，并主动广播 OSC 10/11 颜色
    /// （opencode 等 TUI 启动时会查询终端颜色来匹配自己的配色）。
    /// 当前实际生效的主题深浅：跟随系统时取系统偏好，否则取用户设置。
    fn effective_dark(&self) -> bool {
        if !self.config.settings.follow_system {
            return self.config.settings.dark_mode;
        }
        // 直接读注册表：egui system_theme() 依赖 WM_SETTINGCHANGE，
        // 窗口未激活/消息丢失时返回 None 导致跟随系统失效。
        #[cfg(target_os = "windows")]
        {
            query_windows_dark_mode()
        }
        #[cfg(not(target_os = "windows"))]
        {
            matches!(self.ctx.system_theme(), None | Some(egui::Theme::Dark))
        }
    }

    fn broadcast_theme(&mut self) {
        let dark = self.effective_dark();
        // rgb 分量必须是 1~4 位十六进制（X 约定，表示 16 位值）：之前发 6 位
        // （"rgb:ffffff/…"）是非法格式，opencode 解析出错值后用坏调色板重绘，
        // 表现为字体颜色错、文字残缺、栅格乱，且切回主题也不恢复。
        let (fg, bg) = if dark { ("ffff", "1616/1616/1a1a") } else { ("0000", "ffff/ffff/ffff") };
        let msg = format!("\x1b]10;rgb:{fg}/{fg}/{fg}\x1b\\\x1b]11;rgb:{bg}\x1b\\")
            .into_bytes();
        for tab in &mut self.tabs {
            if let Tab::Session(s) = tab {
                s.theme_dark
                    .store(dark, std::sync::atomic::Ordering::Relaxed);
// 无布局缓存后可免清理：galley 每帧现排（见 terminal.rs 渲染循环），
                // 只作废 ANSI 回写缓存。
                s.caret_scan = None;
                s.cached_ansi_rgb = None;
                // 索引色烘焙表取 adapt_*(dark)：主题切换时必须作废，
                // 否则深/浅适配的旧表会钉住新主题的颜色。
                s.cached_color_lut = None;
                // 只推给应答过 OSC 10/11/4 颜色查询的会话（opencode 等）。
                // shell/cmd 从不查询这类序列，收到 `ESC]10;...ESC\` 会把 OSC 终止符
                // 的 `\` 直接回显成“自动输入了反斜杠”，不能广播。
                if !s.exited.load(Ordering::Acquire)
                    && s.osc_theme_aware
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    let _ = s.writer.try_send(msg.clone());
                }
            }
        }
    }

    fn switch_tab_command(&mut self, idx: usize, cmd: String) {
        if idx == 0 || idx >= self.tabs.len() {
            return;
        }
        let Some(Tab::Session(s)) = self.tabs.get_mut(idx) else { return };
        if s.cmd.trim() == cmd.trim() {
            return;
        }
        let dir = s.dir.clone();
        let title = s.title.clone();
        // 将 child 和 master 都移到后台线程异步清理，
        // 避免 Child::drop / MasterPty::drop 阻塞 UI 线程。
        s.kill_in_background();
        // 用 Placeholder 替换而非 remove：保持页签位置不变。
        self.tabs[idx] = Tab::Placeholder { title: title.clone() };
        self.refresh_focus();
        self.pending_relaunch.push(PendingRelaunch {
            tab_index: idx,
            title,
            dir,
            cmd,
        });
        self.status = Some("正在切换命令...".to_string());
    }

/// 状态栏：只画「要动手 / 出错了」的消息（更新提示、失败、需选择的提示）。
/// 「已复制选中的文本」「已收起设置」这类流水账、常驻操作教程与会话摘要一律不画。
/// 没有消息就留空行，不再往底栏塞字。
    /// 状态栏这条消息是不是「发现新版本」提示（可点 → 跳设置页顶部下载）。
    ///
    /// **只看文案，不看 `update_latest` 是否还在**：检查更新回来的那条事件会把
    /// `update_latest` 清掉（下载完成时也会），而提示文本还会在状态栏里待一会儿。
    /// 早先要求 `update_latest.is_some() && …`，于是提示明明还在，却已经既没有
    /// 手型光标、也点不动了。
    fn status_msg_is_update_hint(text: &str) -> bool {
        text.contains("新版本")
    }

    /// 只有更新提示与「不处理就出问题」的消息值得占底栏。
    fn status_msg_is_essential(text: &str) -> bool {
        Self::status_msg_is_update_hint(text)
            || [
                "失败", "错误", "不存在", "无法", "请选择", "请先", "未检测到", "崩溃", "已退出",
            ]
            .iter()
            .any(|k| text.contains(*k))
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let Some(text) = self
            .status
            .as_deref()
            .filter(|s| Self::status_msg_is_essential(s))
        else {
            return;
        };
        // “发现新版本 …” 点一下直达设置页顶部的更新横幅（下载按钮在那儿）。
        let is_update_hint = Self::status_msg_is_update_hint(text);
        // 以状态栏实际背景为基准兜底，杜绝背景与文字同色；override_text_color
        // 优先级更高，画这条消息时临时清掉。
        let color = forced_contrast_color(ui_warn(ui), ui.visuals().panel_fill);
        let saved_override = ui.visuals().override_text_color;
        ui.visuals_mut().override_text_color = None;
        let copy_snapshot = text.to_string();
        let msg_w = ui.available_width();
        let row_h = ui
            .spacing()
            .interact_size
            .y
            .max(ui.text_style_height(&egui::TextStyle::Body));
        // add_sized 会把 label 居中；left_to_right(Center) + halign(Min) 钉回左侧。
        let mut label_resp = ui
            .allocate_ui_with_layout(
                egui::vec2(msg_w, row_h),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(text).color(color))
                            .truncate()
                            .halign(egui::Align::Min)
                            .sense(if is_update_hint {
                                egui::Sense::click()
                            } else {
                                egui::Sense::hover()
                            }),
                    )
                },
            )
            .inner;
        if is_update_hint {
            // egui 0.36 的手型叫 PointingHand；面板/滚动区可能后写光标，再钉一次。
            label_resp = label_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        ui.visuals_mut().override_text_color = saved_override;
        let label_resp = label_resp.on_hover_text(if is_update_hint {
            format!("{copy_snapshot}\n（点击跳到设置页顶部下载）")
        } else {
            copy_snapshot.clone()
        });
        // 右键复制整条消息（错误可直接复制去反馈）。
        label_resp.context_menu(|ui| {
            if ui
                .button("📋 复制")
                .on_hover_text("复制整条状态栏消息到剪贴板")
                .clicked()
            {
                ui.ctx().copy_text(crate::session::sanitize_clipboard_text(&copy_snapshot));
                ui.close();
            }
        });
        if is_update_hint && label_resp.clicked() {
            self.open_settings();
        }
    }

    fn home_ui(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("project_list")
            .resizable(true)
            .default_size(280.0)
            .show(ui, |ui| {
                ui.add_space(6.0);
                ui.heading("项目列表");
                ui.separator();
                ui.horizontal(|ui| {
                    // 设置是页签栏里常驻的「⚙ 设置」页签（首页右边），左侧面板
                    // 这一行只留「＋ 添加」。
                    if ui.button("＋ 添加").clicked() {
                        self.input = Some(InputDialog::AddProject {
                            name: String::new(),
                            path: String::new(),
                        });
                    }
                });
                // 搜索框 + 排序文本按钮（点击循环切换：默认 → 升序 → 降序 → 默认）
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .desired_width(ui.available_width() - 70.0)
                            .hint_text("搜索项目名/目录..."),
                    );
let label = match self.config.settings.project_sort {
                        ProjectSort::Default => "默认顺序",
                        ProjectSort::NameAsc => "名称升序",
                        ProjectSort::NameDesc => "名称降序",
                    };
                    if ui.button(label).clicked() {
                        self.config.settings.project_sort = match self.config.settings.project_sort {
                            ProjectSort::Default => ProjectSort::NameAsc,
                            ProjectSort::NameAsc => ProjectSort::NameDesc,
                            ProjectSort::NameDesc => ProjectSort::Default,
                        };
                        self.persist_config();
                    }
                });
                // 隐藏项目切换
                let hidden_count = self.config.projects.iter().filter(|p| p.hidden).count();
                if hidden_count > 0 {
let label = if self.config.settings.show_hidden {
                        format!("隐藏项目 ({hidden_count}) - 点击隐藏")
                    } else {
                        format!("显示隐藏项目 ({hidden_count})")
                    };
                    if ui.button(label).clicked() {
                        self.config.settings.show_hidden = !self.config.settings.show_hidden;
                        self.persist_config();
                    }
                }
                ui.separator();
                if self.config.projects.is_empty() {
                    ui.label(RichText::new("暂无项目，点击「＋ 添加」创建一个。").weak());
                }
                // 过滤项目列表
                let query = self.search_query.trim().to_lowercase();
                let filtered_indices: Vec<usize> = self.config
                    .projects
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| {
if !self.config.settings.show_hidden && p.hidden { return false; }
                        if query.is_empty() { return true; }
                        p.name.to_lowercase().contains(&query)
                            || p.path.to_lowercase().contains(&query)
                    })
                    .map(|(i, _)| i)
                    .collect();
                // 升/降序仅作用于显示层：按名称首字排序 filtered_indices（原始索引），
                // 无论何种排序都不改动 config.projects —— 自定义顺序仍由拖拽重排单独完成。
                let mut display_indices = filtered_indices;
match self.config.settings.project_sort {
                    ProjectSort::Default => {}
                    ProjectSort::NameAsc => display_indices.sort_by(|&a, &b| {
                        self.config.projects[a]
                            .name
                            .chars()
                            .next()
                            .cmp(&self.config.projects[b].name.chars().next())
                    }),
                    ProjectSort::NameDesc => display_indices.sort_by(|&a, &b| {
                        self.config.projects[b]
                            .name
                            .chars()
                            .next()
                            .cmp(&self.config.projects[a].name.chars().next())
                    }),
                }
                let sel = self.selected_project;
                let sel_fill = ui.visuals().selection.bg_fill;
                let mut actions: Vec<ProjectAction> = Vec::new();
                // 目录存在性批量走 TTL 缓存（每帧全列表 is_dir 是磁盘调用）。
                let exists_list: Vec<bool> = {
                    let cache = &mut self.dir_exists_cache;
                    self.config
                        .projects
                        .iter()
                        .map(|p| dir_exists(cache, &p.path))
                        .collect()
                };
                // 各行矩形（索引 → rect），拖动落位时用来定位插入点。
                let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();
                let mut drag_index: Option<usize> = None;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for &i in &display_indices {
                            let p = &self.config.projects[i];
                            let exists = exists_list[i];
                            let hidden_mark = if p.hidden { " [隐藏]" } else { "" };
                            let label = if exists {
                                format!("● {}{}", p.name, hidden_mark)
                            } else {
                                format!("○ {}{}  (目录不存在)", p.name, hidden_mark)
                            };
                            let color = if exists {
                                ui.visuals().text_color()
                            } else {
                                ui_warn(ui)
                            };
                            // 整行可点可拖（click_and_drag 由 egui 延迟判定拖动，纯点击天然保留）；
                            // min_size 撑满行宽，整条都能点击/拖起，比只点文字好操作。
                            let resp = ui.add(
                                egui::Button::selectable(sel == i, RichText::new(label).color(color))
                                    .sense(egui::Sense::click_and_drag())
                                    .min_size(egui::vec2(ui.available_width(), 0.0)),
                            );
                            if resp.clicked() {
                                actions.push(ProjectAction::Select(i));
                            }
                            // 双击快速启动（首击已计入 clicked 完成选中，第二击两者同时触发，
                            // 按先后顺序 Select 先于 Launch 执行，选中状态无竞争）。
                            if resp.double_clicked() {
                                actions.push(ProjectAction::Launch(i));
                            }
                            // 右键菜单：目录相关动作在目录不存在时置灰。
                            resp.context_menu(|ui| {
                                if ui
                                    .add_enabled(exists, egui::Button::new("▶ 启动 (内嵌页签)"))
                                    .on_hover_text("启动内嵌终端页签")
                                    .clicked()
                                {
                                    actions.push(ProjectAction::Launch(i));
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(exists, egui::Button::new("📂 打开目录"))
                                    .on_hover_text("在资源管理器中打开该目录")
                                    .clicked()
                                {
                                    actions.push(ProjectAction::OpenDir(i));
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(exists, egui::Button::new("⌨ 在 VSCode 打开"))
                                    .on_hover_text("用 VS Code 打开该目录（需安装 code 命令并加入 PATH）")
                                    .clicked()
                                {
                                    actions.push(ProjectAction::OpenVSCode(i));
                                    ui.close();
                                }
                                ui.separator();
                                let hide_label = if p.hidden { "取消隐藏" } else { "隐藏项目" };
                                if ui.button(hide_label).clicked() {
                                    actions.push(ProjectAction::ToggleHide(i));
                                    ui.close();
                                }
                                if ui.button("重命名").clicked() {
                                    actions.push(ProjectAction::Rename(i));
                                    ui.close();
                                }
                                if ui.button("改路径").clicked() {
                                    actions.push(ProjectAction::EditPath(i));
                                    ui.close();
                                }
                                if ui
                                    .button("删除")
                                    .on_hover_text("从列表中移除该项目（不改动磁盘文件）")
                                    .clicked()
                                {
                                    actions.push(ProjectAction::Delete(i));
                                    ui.close();
                                }
                            });
                            // 拖动悬浮帧：记录源索引；行矩形供落位定位。
                            // 升/降序视图下显示顺序与原始数据不一致，禁用拖拽重排。
                            if resp.dragged() && self.config.settings.project_sort == ProjectSort::Default {
                                drag_index = Some(i);
                            }
                            row_rects.push((i, resp.rect));
                        }
                        // 拖动到列表上下边缘时自动滚动，让拖拽能到达视野外的项目。
                        if self.drag_project.is_some()
                            && let Some(pos) = ui.ctx().pointer_interact_pos()
                        {
                            let clip = ui.clip_rect();
                            let edge = 28.0;
                            let dy = if pos.y < clip.top() + edge {
                                -24.0
                            } else if pos.y > clip.bottom() - edge {
                                24.0
                            } else {
                                0.0
                            };
                            if dy != 0.0 {
                                ui.scroll_with_delta(egui::vec2(0.0, dy));
                                ui.ctx().request_repaint();
                            }
                        }
                    });
                // 拖动状态跨帧保存在 self.drag_project：拖动中的每一帧刷新源索引，
                // 松手帧（dragged() 已变 false）靠它仍拿得到 from。
                // 升/降序视图下显示顺序与原始数据不一致，禁用拖拽重排。
                if self.config.settings.project_sort != ProjectSort::Default {
                    drag_index = None;
                }
                if let Some(i) = drag_index {
                    self.drag_project = Some(i);
                }
                if self.config.settings.project_sort == ProjectSort::Default
                    && let Some(from) = self.drag_project
                {
                    let pointer = ui.ctx().pointer_interact_pos();
                    // 悬停目标：指针所在行的上半 → 插到它前面，下半 → 后面；
                    // 落在最后一行下方 → 末尾，第一行上方 → 开头。
                    let mut target: Option<(usize, f32)> = None;
                    if let Some(pos) = pointer {
                        for (i, rect) in &row_rects {
                            if pos.y >= rect.top() && pos.y <= rect.bottom() {
                                let by = if pos.y < rect.center().y {
                                    rect.top()
                                } else {
                                    rect.bottom()
                                };
                                target = Some((*i, by));
                                break;
                            }
                        }
                        if target.is_none() {
                            if let Some((last_i, last)) = row_rects.last()
                                && pos.y > last.bottom()
                            {
                                target = Some((*last_i, last.bottom()));
                            }
                            if let Some((first_i, first)) = row_rects.first()
                                && pos.y < first.top()
                            {
                                target = Some((*first_i, first.top()));
                            }
                        }
                    }
                    // 插入指示线：横贯列表宽度的细横线。
                    if let Some((_, by)) = target {
                        let area = egui::Rect::from_min_max(
                            egui::pos2(ui.max_rect().left(), by - 1.5),
                            egui::pos2(ui.max_rect().right(), by + 1.5),
                        );
                        ui.painter().rect_filled(area, 0.0, sel_fill);
                    }
                    if ui.input(|i| i.pointer.any_released()) {
                        self.drag_project = None;
                        if let Some((hov, _)) = target {
                            let insert_at = match pointer.and_then(|pos| {
                                row_rects
                                    .iter()
                                    .find(|(ii, _)| *ii == hov)
                                    .map(|(_, r)| (pos, *r))
                            }) {
                                Some((pos, r)) => {
                                    if pos.y < r.center().y {
                                        hov
                                    } else {
                                        hov + 1
                                    }
                                }
                                None => hov + 1,
                            };
                            self.move_project(from, insert_at);
                            self.save_config("已调整项目顺序".to_string());
                        }
                    }
                }
                for action in actions {
                    match action {
                        ProjectAction::Select(i) => {
                            self.selected_project = i;
                            self.screen = Screen::Main;
                        }
                        ProjectAction::Launch(i) => {
                            self.selected_project = i;
                            self.launch_selected();
                        }
                        ProjectAction::OpenDir(i) => {
                            self.selected_project = i;
                            let Some(p) = self.config.projects.get(i) else { continue };
                            let dir = p.path.clone();
                            if Path::new(&dir).is_dir() {
                                self.open_explorer(&dir);
                            } else {
                                self.status = Some(format!("目录不存在: {dir}"));
                            }
                        }
                        ProjectAction::OpenVSCode(i) => {
                            self.selected_project = i;
                            let Some(p) = self.config.projects.get(i) else { continue };
                            let dir = p.path.clone();
                            if Path::new(&dir).is_dir() {
                                self.open_in_vscode(&dir);
                            } else {
                                self.status = Some(format!("目录不存在: {dir}"));
                            }
                        }
                        ProjectAction::Rename(i) => {
                            self.selected_project = i;
                            self.open_rename();
                        }
                        ProjectAction::EditPath(i) => {
                            self.selected_project = i;
                            self.open_edit_path();
                        }
                        ProjectAction::Delete(i) => {
                            self.selected_project = i;
                            self.request_delete();
                        }
                        ProjectAction::ToggleHide(i) => {
                            if let Some(p) = self.config.projects.get_mut(i) {
                                p.hidden = !p.hidden;
                                let msg = if p.hidden {
                                    format!("已隐藏: {}", p.name)
                                } else {
                                    format!("已取消隐藏: {}", p.name)
                                };
                                self.selected_project = i;
                                self.save_config(msg);
                            }
                        }
                    }
                }
            });

        egui::CentralPanel::default().show(ui, |ui| {
            self.project_detail_ui(ui);
        });
    }

    fn project_detail_ui(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        let Some(p) = self.config.projects.get(self.selected_project).cloned() else {
            ui.heading("欢迎使用 TUI 项目管理器");
            ui.add_space(6.0);
            ui.label("在左侧选择或添加一个项目，然后点击「启动」，将在一个内嵌终端页签中于该项目目录运行配置的 TUI 程序。");
            return;
        };
        let exists = dir_exists(&mut self.dir_exists_cache, &p.path);

        ui.heading(&p.name);
        ui.separator();
        ui.label("路径:");
        ui.monospace(&p.path);
        ui.label(
            RichText::new(if exists {
                "✓ 目录存在"
            } else {
                "✗ 目录不存在"
            })
            .color(if exists { ui_ok(ui) } else { ui_warn(ui) }),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let launch = ui.add_enabled(
                exists,
                egui::Button::new(RichText::new("▶ 启动 (内嵌页签)").strong()),
            );
            if launch.clicked() {
                self.launch_selected();
            }
            let open_dir = ui.add_enabled(
                exists,
                egui::Button::new(RichText::new("📂 打开目录")),
            );
            if open_dir.clicked() {
                self.open_explorer(&p.path);
            }
            let open_vscode = ui
                .add_enabled(exists, egui::Button::new("⌨ 在 VSCode 打开"))
                .on_hover_text("用 VS Code 打开该目录（需安装 code 命令并加入 PATH）");
            if open_vscode.clicked() {
                self.open_in_vscode(&p.path);
            }
            if ui.button("重命名").clicked() {
                self.open_rename();
            }
            if ui.button("改路径").clicked() {
                self.open_edit_path();
            }
            if ui.button("删除").clicked() {
                self.request_delete();
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "TUI 命令: {}  （在设置中修改）",
                    self.config.settings.tui_command
                ))
                .weak(),
            );
            if ui
                .small_button("复制")
                .on_hover_text("把当前正在使用的 TUI 启动命令复制到剪贴板")
                .clicked()
            {
                self.ctx.copy_text(crate::session::sanitize_clipboard_text(&self.config.settings.tui_command));
                self.status = Some(format!(
                    "已复制启动命令: {}",
                    self.config.settings.tui_command
                ));
            }
        });
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        // 别处（如状态栏的自动安装）改过配置时热更新本页快照。
        self.sync_settings_snapshot();
        ui.add_space(8.0);
        ui.heading("设置");
        ui.separator();
        // 有可更新/可安装的东西时，页顶会摆一个更新区（带下载/取消/重启按钮）。
        // 不占平时的版面：没得下就整块不画，用户不用在一堆设置里找“没得下”。
        self.update_zone_ui(ui);
        // 三大块内容都很长（命令列表 / 路径列表 / 供应商+模型表），平时用不上，
        // 全摊开会把「设置」顶成好几屏。故都做成折叠面板（手风琴，严格互斥：同
        // 一时刻只展开一块，点另一块就自动收起）：收起时只剩标题行 + 一句摘要
        // （条数 / 当前项），展开才画正文。
        // 常用四项（检查更新 / 深浅色 / 打开两个目录）从状态栏右下角「⋯ 更多」
        // 搬来，摆在三大块上面 —— 那个按钮连同弹层已删。
        self.settings_quick_actions_ui(ui);
        self.load_settings_sec_once(ui);
        self.commands_section_ui(ui);
        self.tool_dirs_section_ui(ui);
        self.providers_section_ui(ui);
        self.keyboard_section_ui(ui);
        ui.add_space(12.0);
        self.notify_section_ui(ui);
        ui.separator();
        ui.add_space(6.0);
        self.tab_state_section_ui(ui);
        ui.separator();
        ui.add_space(6.0);
        self.update_interval_section_ui(ui);
        ui.separator();
        ui.add_space(6.0);
        self.render_section_ui(ui);
        ui.separator();
        ui.add_space(6.0);
        // 帧率设置已整体移除（曾可调 30 FPS）：持续高帧率重绘会干扰 Windows
        // 悬停激活窗口（焦点随鼠标）
        // 921f062/0ae5904）。根治 = 去掉可调档，锁死 10 FPS（BUSY_FRAME_MS）。
        ui.add_space(12.0);
        // 窗口自己的操作方法（这是浮层，不是页签，没人会「先猜一下」怎么挪）。
        self.window_section_ui(ui);
        ui.add_space(6.0);
        ui.label(RichText::new(format!("配置文件: {}", self.config_path.display())).weak());
    }


    /// 设置页「⌨️ 快捷键拦截」区：列出当前被拦截的按键组合，可删除、可录制新增。
    /// 命中的组合不会写进 PTY（Ctrl+C 例外：它走 Event::Copy 做选区复制）。
    /// 录制走 egui 事件流：点「录制」后等待下一个按键（带修饰键），记下它的
    /// Debug 名与修饰键状态。
    fn keyboard_section_ui(&mut self, ui: &mut egui::Ui) {
        use crate::config::KeyCombo;

        // 与其他设置块一致的手风琴：展开放正文，互斥由 open_settings_sec 统一管。
        let id = "settings_sec_keys";
        let force_open = self.open_settings_sec == Some(id);
        let want = Self::settings_section(ui, id, force_open, "⌨️ 快捷键拦截".to_string(), |ui| {
            ui.label(
                RichText::new(
                    "命中的按键组合不会写进终端（PTY）。例如 Ctrl+D 在 pi 里会强关终端，默认已拦截 Ctrl+C / Ctrl+D。精确匹配：多一个或少一个修饰键都不算命中。",
                )
                .weak()
                .small(),
            );

            // 录制按钮：点一下进入录制态，下一次按键事件即录入。
            // 本帧刚点下按钮时跳过捕获：否则用 Space/Enter 激活按钮的那一下
            // 会被当成"用户录的快捷键"记进去。
            let just_started = {
                let label = if self.key_recording { "⏹ 取消录制" } else { "＋ 录制快捷键" };
                let clicked = ui.button(label).clicked();
                if clicked {
                    self.key_recording = !self.key_recording;
                    ui.ctx().request_repaint();
                }
                clicked && self.key_recording
            };
            if self.key_recording {
                ui.label(
                    RichText::new("请按下要拦截的组合键（如 Ctrl+D）…")
                        .color(ui.visuals().warn_fg_color)
                        .small(),
                );
                // 录制：从本帧事件里找第一个 Key pressed，且带至少一个修饰键。
                // 纯字母（无修饰）不收：那会让正常打字全被吞掉。
                // 修饰键本身（Ctrl/Shift/Alt/Command）也不收：它只是组合的前半截。
                let mut captured: Option<KeyCombo> = None;
                if !just_started {
                    ui.input(|i| {
                        for ev in &i.events {
                            if let egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                ..
                            } = ev
                            {
                                let key_name = format!("{:?}", key);
                                // 修饰键本身不收（只按 Ctrl/Shift/Alt 还没组成组合）。
                                // ponytail: egui 0.36 用 ControlLeft/SuperRight 等名（非 Ctrl/Command），
                                // 旧名保留兼容；若上游再改命名需同步此名单。
                                if matches!(
                                    key_name.as_str(),
                                    "Ctrl" | "Shift" | "Alt" | "Command"
                                        | "ControlLeft" | "ControlRight"
                                        | "ShiftLeft" | "ShiftRight"
                                        | "AltLeft" | "AltRight"
                                        | "SuperLeft" | "SuperRight"
                                ) {
                                    continue;
                                }
                                let ctrl = modifiers.ctrl || modifiers.command;
                                let alt = modifiers.alt;
                                let shift = modifiers.shift;
                                if ctrl || alt || shift {
                                    captured = Some(KeyCombo {
                                        key: key_name,
                                        ctrl,
                                        alt,
                                        shift,
                                    });
                                    break;
                                }
                            }
                        }
                    });
                }
                if let Some(combo) = captured {
                    self.key_recording = false;
                    let name = combo.display();
                    if !self.config.settings.blocked_keys.contains(&combo) {
                        self.config.settings.blocked_keys.push(combo);
                        self.save_config(format!("已添加拦截快捷键：{name}"));
                    } else {
                        self.status = Some(format!("快捷键 {name} 已在拦截列表中"));
                    }
                    ui.ctx().request_repaint();
                }
            }

            // 列出所有已拦截组合，每行一个删除按钮。
            let mut remove_idx: Option<usize> = None;
            for (idx, combo) in self.config.settings.blocked_keys.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}. {}", idx + 1, combo.display()));
                    if ui.small_button("❌").on_hover_text("不再拦截此组合").clicked() {
                        remove_idx = Some(idx);
                    }
                });
            }
            if let Some(idx) = remove_idx {
                let combo = self.config.settings.blocked_keys.remove(idx);
                self.save_config(format!("已移除拦截快捷键：{}", combo.display()));
            }
        });
        if let Some(want_open) = want {
            self.note_settings_sec_clicked(ui, id, want_open);
        }
    }

    fn render_section_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("🖥️ 渲染").strong());
        let mut gpu = self.config.settings.gpu_accel;
        if ui
            .checkbox(&mut gpu, "GPU 字形加速")
            .on_hover_text(
                "开：字形预光栅化进纹理图集，逐格提交顶点（快，但每页图集约 4MB 内存 + 显存）。\n\
                 关（默认）：每格走 egui 文本排版，不建图集/纹理/网格，内存更低。\n\
                 切换立即生效：关掉时释放所有页签的图集句柄与网格。\n\
                 注：整个界面仍由 OpenGL 后端绘制，这里只控制终端字形。",
            )
            .changed()
        {
            self.config.settings.gpu_accel = gpu;
            if !gpu {
                for tab in &mut self.tabs {
                    if let Tab::Session(s) = tab {
                        s.gpu = None;
                    }
                }
            }
            ui.ctx().request_repaint();
            self.save_config(if gpu {
                "已开启 GPU 字形加速".to_string()
            } else {
                "已关闭 GPU 字形加速（省内存）".to_string()
            });
        }
    }

    /// 设置窗口「🪟 本窗口」区：说明怎么关、怎么挪、怎么恢复默认位置。
    ///
    /// 单独画出来是因为浮层的操作没有页签那么自明（旧版它是常驻页签，关不掉也
    /// 拖不动，用户没有任何可期待的操作；现在能关能拖了，得告诉人去哪儿关）。
    fn window_section_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("🪟 本窗口").strong());
        ui.label(
            RichText::new(
                "拖动顶部标题栏「⚙ 设置」可移动本窗口，点标题栏右端的 × 或右下角\
                 「⚙ 设置」按钮即可收起；位置会自动记住。",
            )
            .weak()
            .small(),
        );
        let reset = ui
            .button("⌂ 回到右下角")
            .on_hover_text("把设置窗口放回默认位置（右下角），并随窗口缩放自动跟随");
        if reset.clicked() {
            // 清掉存档 = 回到「跟着右下角走」的默认行为；本帧的缓存位置也立刻
            // 按新规则重算，免得画面闪一下再跳回来。
            self.config.settings.settings_win_pos = None;
            self.settings_win_pos = self.settings_win_pos_of(ui.max_rect());
            self.save_config("设置窗口已回到右下角".to_string());
        }
    }

    /// 设置页的「提醒」区：系统通知 / 任务栏闪烁两个开关 + 规则说明。
    /// 两个都可独立关：全关 = 只剩页签 ✅ 图标（提醒这件事本身没有开关，
    /// 判据与图标同源，关提醒等于关掉状态机的输出）。
    fn notify_section_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("🔔 提醒").strong());
        let mut toast = self.config.settings.notify_toast;
        let mut flash = self.config.settings.notify_flash;
        let mut dirty = false;
        if ui
            .checkbox(&mut toast, "系统通知")
            .on_hover_text("Windows 通知中心弹 toast（首次弹之前会在 HKCU 注册一次 AppUserModelID）")
            .changed()
        {
            dirty = true;
        }
        if ui
            .checkbox(&mut flash, "任务栏闪烁")
            .on_hover_text("任务栏图标持续闪到窗口回到前台")
            .changed()
        {
            dirty = true;
        }
        ui.label(
            RichText::new(
                "「运行结束」（子进程真的退出时）与「任务完成」（终端静默启发式）都走这两个开关；\
                 两个都关就只剩页签 ✅ 图标。\n\
                 免除提醒的只有「人正看着」的那一页（当前页签**且**应用在前台）；\n\
                 应用失焦时当前页签同样会亮 ✅、同样会提醒。",
            )
            .weak()
            .small(),
        );
        if dirty {
            self.config.settings.notify_toast = toast;
            self.config.settings.notify_flash = flash;
            self.save_config("提醒设置已保存".to_string());
        }
    }

    /// 设置页的「页签状态」区：✅ 判完成的**延迟静默门槛**（`done_quiet_ms`，内部毫秒存储）。
    ///
    /// 这个数就是 README 里那条固有边界的旋钮：屏幕启发式分不清「回合中途的
    /// 静默」与「真跑完了」，只能整体后延一段时间才判完成。调大 → 少谎报完成
    /// 但 ✅ 更晚亮；调小 → ✅ 更快亮但更易误判。没有两头都好的值，所以开放成
    /// 设置，按自己手上 agent 的节奏调。
    fn tab_state_section_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("🚦 页签状态").strong());
        // 秒输入（最多两位小数）：缓冲留在 App 里，编辑期只更新内存配置不落盘；
        // 失焦/点 ±1 时按夹紧值回填并写一次 config.json。
        let mut buf = std::mem::take(&mut self.done_quiet_edit);
        let mut commit_now = false;
        let (resp, minus, plus) = ui
            .horizontal(|ui| {
                ui.label("判完成延迟");
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut buf)
                            .desired_width(80.0)
                            .hint_text("3.00"),
                    )
                    .on_hover_text(
                        "屏幕（任一可见格）静止满这个时长才判「跑完了」、页签才亮 ✅。\n\
                         单位：秒，可输入两位小数；合法范围 1.00 ~ 300.00 秒。\n\
                         调大：更少谎报完成，但 ✅ 晚亮；调小：✅ 早亮，但回合中途的静默\
                         （等首个 token / 跑一条不出字的命令）会被误判成完成。",
                    );
                ui.label("秒");
                let minus = ui.button("-1").on_hover_text("减少 1 秒").clicked();
                let plus = ui.button("+1").on_hover_text("增加 1 秒").clicked();
                (resp, minus, plus)
            })
            .inner;
        ui.label(
            RichText::new(
                "屏幕（任一可见格）静止满这个时长且期间一格都没变，页签才亮 ✅；在此之前一律 \
                 🔄（含进度条每跳只改 1~3 格）。「任务完成」的系统通知另有更严的 10s 静默门槛，\
                 不随这里变。",
            )
            .weak()
            .small(),
        );

        let sanitize_sec = |s: &mut String| {
            let mut out = String::with_capacity(s.len());
            let mut dot = false;
            let mut frac = 0usize;
            for c in s.chars() {
                if c.is_ascii_digit() {
                    if dot {
                        if frac < 2 {
                            out.push(c);
                            frac += 1;
                        }
                    } else {
                        out.push(c);
                    }
                } else if c == '.' && !dot {
                    out.push('.');
                    dot = true;
                }
            }
            *s = out;
        };

        if minus || plus {
            let delta: i64 = if plus { 1000 } else { -1000 };
            let ms = (self.config.settings.done_quiet_ms as i64 + delta)
                .clamp(config::DONE_QUIET_MIN_MS as i64, config::DONE_QUIET_MAX_MS as i64)
                as u64;
            self.config.settings.done_quiet_ms = ms;
            buf = format!("{:.2}", ms as f64 / 1000.0);
            commit_now = true;
        } else if resp.changed() {
            sanitize_sec(&mut buf);
            if let Ok(sec) = buf.parse::<f64>() {
                let ms = (sec * 1000.0).round() as i64;
                if ms >= 0 {
                    self.config.settings.done_quiet_ms =
                        config::clamp_done_quiet_ms(ms as u64);
                }
            }
        }
        // 失焦：出界/非法输入在这里被夹回并回显，只写一次盘。±1 立即落盘。
        if resp.lost_focus() || commit_now {
            let ms = self.config.settings.done_quiet_ms;
            buf = format!("{:.2}", ms as f64 / 1000.0);
            self.save_config(format!("页签状态已保存：判完成延迟 {:.2} 秒", ms as f64 / 1000.0));
        }
        self.done_quiet_edit = buf;
    }

    /// 设置页的「🔄 自动检查更新」区：间隔以分钟输入（默认 60）。
    ///
    /// 启动时会检查一次，此后按这个间隔静默检查；手动点「🔄 检查更新」会
    /// 重置计时。编辑期只更新内存配置不落盘，失焦/±1 时按夹紧值回填并写盘。
    fn update_interval_section_ui(&mut self, ui: &mut egui::Ui) {
        use crate::config::{
            clamp_update_check_interval_minutes, UPDATE_CHECK_INTERVAL_MAX_MINUTES,
            UPDATE_CHECK_INTERVAL_MIN_MINUTES,
        };

        ui.label(RichText::new("🔄 自动检查更新").strong());
        let mut auto_dl = self.config.settings.auto_download_update;
        if ui
            .checkbox(&mut auto_dl, "自动下载更新")
            .on_hover_text(
                "开：检查发现本软件 / pi / opencode 有新版本（或未安装）时自动下载安装，无需手动点「⬇ 下载 / ⬇ 安装」。
                 关：发现新版本只在状态栏/设置页提示，由你决定是否下载。
                 下载进度与取消按钮仍在设置页顶部更新区。",
            )
            .changed()
        {
            self.config.settings.auto_download_update = auto_dl;
            self.save_config(if auto_dl {
                "已开启自动下载更新".to_string()
            } else {
                "已关闭自动下载更新".to_string()
            });
            // 刚勾上时若已经发现了新版本 / 未安装的工具，直接开工，不必等下一轮检查。
            if auto_dl {
                self.auto_start_pending_updates();
            }
        }
        let mut buf = std::mem::take(&mut self.update_interval_edit);
        let mut commit_now = false;
        let (resp, minus, plus) = ui
            .horizontal(|ui| {
                ui.label("检查间隔");
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut buf)
                            .desired_width(80.0)
                            .hint_text("60"),
                    )
                    .on_hover_text(
                        "自动检查 GitHub Release 新版本的间隔（分钟）。\n\
                         合法范围 1 ~ 1440 分钟（24 小时）。\n\
                         启动时会检查一次；手动点「🔄 检查更新」会重置计时。",
                    );
                ui.label("分钟");
                let minus = ui
                    .button("-10")
                    .on_hover_text("减少 10 分钟")
                    .clicked();
                let plus = ui
                    .button("+10")
                    .on_hover_text("增加 10 分钟")
                    .clicked();
                (resp, minus, plus)
            })
            .inner;
        ui.label(
            RichText::new(
                "每隔这段时间静默检查一次本软件的新版本（结果只进状态栏，不弹窗）。\n\
                 调大：减少网络请求、省电；调小：更快发现新版本，但请求更频繁。",
            )
            .weak()
            .small(),
        );

        if minus || plus {
            let delta: i64 = if plus { 10 } else { -10 };
            let m = (self.config.settings.update_check_interval_minutes as i64 + delta)
                .clamp(
                    UPDATE_CHECK_INTERVAL_MIN_MINUTES as i64,
                    UPDATE_CHECK_INTERVAL_MAX_MINUTES as i64,
                ) as u64;
            self.config.settings.update_check_interval_minutes = m;
            buf = format!("{m}");
            commit_now = true;
        } else if resp.changed() {
            // 只收数字字符；空串保留（等失焦回填），非法输入不写配置。
            let digits: String = buf.chars().filter(|c| c.is_ascii_digit()).collect();
            buf = digits;
            if let Ok(m) = buf.parse::<u64>() {
                self.config.settings.update_check_interval_minutes =
                    clamp_update_check_interval_minutes(m);
            }
        }
        if resp.lost_focus() || commit_now {
            let m = self.config.settings.update_check_interval_minutes;
            buf = format!("{m}");
            self.save_config(format!("自动检查更新间隔已保存：{m} 分钟"));
        }
        self.update_interval_edit = buf;
    }

    /// 进设置页时读一次「上次展开哪一块」（egui persisted，与折叠状态一样跨重
    /// 启）。只读一次：`open_settings_sec` 是互斥的唯一真相，每次进来都重读会把
    /// 用户刚点开的块又拉回旧值。
    fn load_settings_sec_once(&mut self, ui: &egui::Ui) {
        if self.settings_sec_loaded {
            return;
        }
        self.settings_sec_loaded = true;
        self.open_settings_sec = match Self::load_open_settings_sec(ui.ctx()) {
            // 首次：默认展开第一块（沿用旧行为），别让设置页一进来空空如也。
            None => SETTINGS_SEC_IDS.first().copied(),
            // 有记录就尊重它（包括用户自己全收起过）。
            Some(sec) => sec,
        };
    }

    /// 设置页页顶的「更新区」：本程序自己的新版本 + pi / opencode 的安装/升级入口。
    /// **只在需要动手时才出现**（本程序有新版可下 / 正在下 / 下完待重启，或某个
    /// 工具可安装/可升级），其余时间整块不画，不占设置页版面。
    ///
    /// 为什么都收在这一处：更新是全局性的（不属于任何一块设置），“有什么可更新”
    /// 一次看完，不必先展开「工具更新路径」才知道 pi 没装；页面一进来就能看到，
    /// 状态栏的「发现新版本 …」提示点一下也正好跳到这里。
    fn update_zone_ui(&mut self, ui: &mut egui::Ui) {
        // 本程序这一路：`update_latest` 单独不够——下载完成事件会把它清回
        // None，那时得靠 update_done 把「重启应用」按钮留在横幅上。
        let self_pending =
            self.update_latest.is_some() || self.downloading || self.update_done;
        // 有任一工具在下 → 也算“有事要办”（工具安装完 exe 就落在 exe 同级目录，
        // 那时 `tool_entry_kind` 会给 None；只看它会让下载中的取消按钮凭空消失）。
        let tools_busy = self.tools.iter().any(|t| t.downloading);
        let tools_pending = tools_busy || self.any_tool_entry_available();
        if !self_pending && !tools_pending {
            return; // 都是最新、工具也都齐了：不画。
        }
        // 描边高亮框：一眼能在这页里找到，且不靠滚动位置。
        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::same(10))
            .stroke(egui::Stroke::new(
                1.0,
                if self_pending {
                    ui.visuals().warn_fg_color
                } else {
                    ui.visuals().text_color()
                },
            ))
            .show(ui, |ui| {
                if self_pending {
                    let tag = self.update_latest.clone();
                    let (icon, head) = if self.update_done {
                        // 下载完成事件会清掉 latest（那条通道不携 tag），故不提版本号。
                        ("✅", "新版本已就绪，重启一下即生效".to_string())
                    } else if self.downloading {
                        (
                            "⬇",
                            match &tag {
                                Some(t) => format!("本程序：正在下载新版本 {t}…"),
                                None => "本程序：正在下载新版本…".to_string(),
                            },
                        )
                    } else {
                        (
                            "⬇",
                            format!(
                                "本程序：发现新版本 {}（当前 {}）",
                                tag.unwrap_or_default(),
                                crate::app_version()
                            ),
                        )
                    };
                    ui.label(RichText::new(format!("{icon} {head}")).strong());
                    ui.horizontal_wrapped(|ui| {
                        self.self_update_buttons_ui(ui);
                    });
                }
                // 工具入口：每个按钮自己判定该不该出现（已装且有新版 / 未装可装 /
                // 装在别处可收进本软件目录），一个都没有时这行不画。
                if tools_pending {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(if self_pending || tools_busy {
                            "工具（pi / opencode）："
                        } else {
                            "⬇ 工具（pi / opencode）可安装 / 升级："
                        })
                        .strong(),
                    );
                    ui.horizontal_wrapped(|ui| {
                        for i in 0..TOOL_SPECS.len() {
                            self.tool_entry_button_ui(ui, i);
                        }
                    });
                }
            });
        ui.add_space(6.0);
    }

    /// 是否至少有一个工具的安装/升级入口按钮会出现（`tool_entry_button_ui` 里
    /// 那套判定的同款，在按钮之外做一次，以便调用方先决定“这一行要不要画”）。
    fn any_tool_entry_available(&self) -> bool {
        self.tools.iter().enumerate().any(|(i, t)| {
            let spec = &TOOL_SPECS[i];
            let fresh = fresh_tool_dir(spec);
            tool_entry_visible(
                t.downloading,
                t.latest.is_some() && !t.missing,
                t.missing,
                fresh.as_ref().is_some_and(|d| d.join(spec.exe_name).is_file()),
                fresh.as_ref().is_some_and(|d| !d.as_os_str().is_empty()),
            )
        })
    }

    /// 折叠块在 egui 里的 id 口径（`settings_section` 要用它驱动展开动画）。
    ///
    /// **必须和 `egui::CollapsingHeader` 内部算出来的那个一模一样**，否则我们动它
    /// 的展开动画它读不到——手风琴就漏了，能同时展开好几块（这坑踩过：egui 先把
    /// salt 压成 u64 再哈希，且 header 还自带一层 `ui.vertical` 子 ui）。
    ///
    /// 三段都要对齐：① `CollapsingHeader::show` 会先包一层 `ui.vertical`，子 ui 的 id
    /// 多一级 `"child"`；② 标题行再用 `IdSalt` 压过的 salt 派生（所以不能图省事直接
    /// `make_persistent_id(id_salt)`，那样哈希的是字符串本身）。口径由测试
    /// `header_id_matches_our_id` 钉住：egui 哪天改了这里会立刻红，不会又悄悄漏成
    /// 「能同时展开两块」。
    fn settings_section_id(ui: &egui::Ui, id_salt: &str) -> egui::Id {
        ui.id()
            .with(egui::IdSalt::new("child"))
            .with(egui::IdSalt::new(id_salt))
    }

/// 设置页顶部的一行常用入口：检查更新 / 深浅色 / 打开用户目录 / 打开软件
    /// 目录。原先是状态栏右下角「⋯ 更多」弹层里的四项，那个按钮连同弹层已删。
    fn settings_quick_actions_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("🔄 检查更新")
                .on_hover_text("从 GitHub Release 检查本软件 + pi + opencode 的最新版本（启动时检查一次，此后按设置页的间隔自动检查）")
                .clicked()
            {
                self.check_updates(false);
            }
            self.theme_button_ui(ui);
            if ui
                .button("📂 打开用户目录")
                .on_hover_text("打开用户目录（%USERPROFILE%），便于修改 agent 配置")
                .clicked()
            {
                let dir = std::env::var("USERPROFILE")
                    .or_else(|_| std::env::var("HOME"))
                    .unwrap_or_else(|_| ".".to_string());
                self.open_explorer(dir);
            }
            if ui
                .button("📂 打开软件目录")
                .on_hover_text("打开本软件 exe 所在的目录（与本软件配置目录同级）")
                .clicked()
            {
                let dir = software_dir().unwrap_or_else(|| PathBuf::from("."));
                self.open_explorer(dir);
            }
        });
        ui.add_space(6.0);
    }

    /// 深浅色轮转按钮：文案就是当前状态，点一下 深色 → 浅色 → 跟随系统 → 深色。
    fn theme_button_ui(&mut self, ui: &mut egui::Ui) {
        let (fs, dark) = (self.config.settings.follow_system, self.effective_dark());
        let label = if fs { "🎨 跟随系统" } else if dark { "🌙 深色" } else { "☀ 浅色" };
        if ui
            .button(label)
            .on_hover_text("点击切换：深色 → 浅色 → 跟随系统（随 Windows 深浅自动切换）")
            .clicked()
        {
            if fs {
                // 跟随系统 → 切回固定深色。
                self.config.settings.follow_system = false;
                self.config.settings.dark_mode = true;
            } else if dark {
                // 深色 → 浅色。
                self.config.settings.dark_mode = false;
            } else {
                // 浅色 → 跟随系统。
                self.config.settings.follow_system = true;
            }
            apply_theme(ui.ctx(), self.effective_dark());
            self.save_config("已切换主题".to_string());
            // 通知所有会话新主题：应答 OSC 10/11 查询 + 主动广播颜色
            // （opencode 等 TUI 会据此匹配自己的配色）。
            self.broadcast_theme();
            // 延迟全量重绘：子进程收到广播后重绘需要时间，晚到的输出可能在清
            // 缓存之后才写入；定时再清一次并强制整帧，兜住这类脏状态。
            self.theme_settle_at =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
            ui.ctx().request_repaint();
        }
    }

    /// 设置页折叠面板 1/3：TUI 启动命令。标题行带摘要（命令数 + 当前选中项），
    /// 收起时只剩这一行。
    fn commands_section_ui(&mut self, ui: &mut egui::Ui) {
        let cur = if self.settings_command.is_empty() {
            "（未选）".to_string()
        } else {
            self.settings_command.clone()
        };
        let title = format!("TUI 启动命令（{} 个 · 当前 {}）", self.settings_commands.len(), cur);
        // 默认展开：三块里启动命令翻得最勤；另外两块默认收起，要用再点开。
        let keep = self.open_settings_sec;
        if let Some(want_open) = Self::settings_section(
            ui,
            "settings_sec_cmds",
            keep == Some("settings_sec_cmds"),
            title,
            |ui| {
                self.commands_body_ui(ui);
            },
        ) {
            self.note_settings_sec_clicked(ui, "settings_sec_cmds", want_open);
        }
    }

    /// 启动命令区正文（折叠面板 1/3 的 body）：选中 / 拖动排序 / 内联编辑 /
    /// 删除 / 复制 / 添加，改动自动保存。
    fn commands_body_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("点击选择启动时要用的命令，可添加多个，拖动排序，改动自动保存。")
                .weak()
                .small(),
        );
        ui.add_space(4.0);

        let mut dirty = false;
        let mut remove_idx: Option<usize> = None;
        // 各行矩形（索引 → rect），拖动落位时用来定位插入点。
        let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();
        let mut drag_index: Option<usize> = None;
        let sel_fill = ui.visuals().selection.bg_fill;
        let n_cmds = self.settings_commands.len();
        for i in 0..n_cmds {
            let cmd = self.settings_commands[i].clone();
            ui.horizontal(|ui| {
                let selected = *cmd == self.settings_command;
                let is_editing = self.settings_edit_idx == Some(i);
                if is_editing {
                    // ── 内联编辑模式：TextEdit + 保存/取消 ──
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings_edit_buffer)
                            .desired_width(280.0),
                    );
                    if ui.small_button("保存").clicked() {
                        let new_cmd = self.settings_edit_buffer.trim().to_string();
                        // 改名也按键判重：改成 `nvim.exe` / `NVIM` 不算新命令。
                        if !new_cmd.is_empty()
                            && !self.has_tui_command(&new_cmd, Some(i))
                        {
                            let old_cmd = std::mem::take(&mut self.settings_commands[i]);
                            if self.settings_command == old_cmd {
                                self.settings_command = new_cmd.clone();
                            }
                            self.settings_commands[i] = new_cmd;
                            dirty = true;
                        } else if !new_cmd.is_empty() {
                            self.status = Some(format!("命令已存在，不重复添加: {new_cmd}"));
                        }
                        self.settings_edit_idx = None;
                    }
                    if ui.small_button("取消").clicked() {
                        self.settings_edit_idx = None;
                    }
                    return; // 编辑行不参与拖动/删除等
                }
                // ── 正常显示模式 ──
                let resp = ui.add(
                    egui::Button::selectable(
                        selected,
                        RichText::new(if selected {
                            format!("◉ {cmd}")
                        } else {
                            format!("○ {cmd}")
                        }),
                    )
                    .sense(egui::Sense::click_and_drag()),
                );
                if resp.clicked() {
                    self.settings_command = cmd.clone();
                    dirty = true;
                }
                if resp.dragged() {
                    drag_index = Some(i);
                }
                row_rects.push((i, resp.rect));
                if ui
                    .small_button("编辑")
                    .on_hover_text("内联编辑此命令")
                    .clicked()
                {
                    self.settings_edit_idx = Some(i);
                    self.settings_edit_buffer = cmd.clone();
                }
                if ui
                    .small_button("删除")
                    .on_hover_text("从命令列表中移除")
                    .clicked()
                {
                    remove_idx = Some(i);
                }
                if ui
                    .small_button("复制")
                    .on_hover_text("把此命令复制到系统剪贴板")
                    .clicked()
                {
                    self.ctx.copy_text(crate::session::sanitize_clipboard_text(&cmd));
                    self.status = Some(format!("已复制命令: {cmd}"));
                }
            });
        }
        // 拖动状态跨帧保存在 self.drag_command：拖动中的每一帧刷新源索引，
        // 松手帧（dragged() 已变 false）靠它仍拿得到 from。
        if let Some(i) = drag_index {
            self.drag_command = Some(i);
        }
        if let Some(from) = self.drag_command {
            let pointer = ui.ctx().pointer_interact_pos();
            // 悬停目标：指针所在行的上半 → 插到它前面，下半 → 后面；
            // 落在最后一行下方 → 末尾，第一行上方 → 开头。
            let mut target: Option<(usize, f32)> = None;
            if let Some(pos) = pointer {
                for (i, rect) in &row_rects {
                    if pos.y >= rect.top() && pos.y <= rect.bottom() {
                        let by = if pos.y < rect.center().y {
                            rect.top()
                        } else {
                            rect.bottom()
                        };
                        target = Some((*i, by));
                        break;
                    }
                }
                if target.is_none() {
                    if let Some((last_i, last)) = row_rects.last()
                        && pos.y > last.bottom()
                    {
                        target = Some((*last_i, last.bottom()));
                    }
                    if let Some((first_i, first)) = row_rects.first()
                        && pos.y < first.top()
                    {
                        target = Some((*first_i, first.top()));
                    }
                }
            }
            // 插入指示线：横贯列表宽度的细横线。
            if let Some((_, by)) = target {
                let area = egui::Rect::from_min_max(
                    egui::pos2(ui.max_rect().left(), by - 1.5),
                    egui::pos2(ui.max_rect().right(), by + 1.5),
                );
                ui.painter().rect_filled(area, 0.0, sel_fill);
            }
            if ui.input(|i| i.pointer.any_released()) {
                self.drag_command = None;
                if let Some((hov, _)) = target {
                    let insert_at = match pointer.and_then(|pos| {
                        row_rects
                            .iter()
                            .find(|(ii, _)| *ii == hov)
                            .map(|(_, r)| (pos, *r))
                    }) {
                        Some((pos, r)) => {
                            if pos.y < r.center().y {
                                hov
                            } else {
                                hov + 1
                            }
                        }
                        None => hov + 1,
                    };
                    // 在原索引空间里算新位置，落下后按新序写回；
                    // settings_command 按值关联，重排后选中项自然跟随，无需修索引。
                    let new_p = if insert_at > from { insert_at - 1 } else { insert_at };
                    if new_p != from {
                        let c = self.settings_commands.remove(from);
                        self.settings_commands.insert(new_p, c);
                        dirty = true;
                    }
                }
            }
        }
        if let Some(i) = remove_idx
            && i < self.settings_commands.len()
        {
            let removed = self.settings_commands.remove(i);
            if self.settings_command == removed {
                self.settings_command = self
                    .settings_commands
                    .first()
                    .cloned()
                    .unwrap_or_default();
            }
            dirty = true;
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.settings_new_command)
                    .desired_width(280.0)
                    .hint_text("新命令，如 lazygit / htop"),
            );
            if ui
                .button("浏览…")
                .on_hover_text("选择可执行文件")
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_title("选择 TUI 可执行文件")
                    .add_filter("可执行文件", &["exe", "bat", "cmd", "com"])
                    .pick_file()
            {
                self.settings_new_command = path.to_string_lossy().to_string();
            }
            let clicked = ui.button("添加").clicked();
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if clicked || enter {
                let cmd = self.settings_new_command.trim().to_string();
                if !cmd.is_empty() && !self.has_tui_command(&cmd, None) {
                    self.settings_commands.push(cmd.clone());
                    self.settings_new_command.clear();
                    dirty = true;
                } else if !cmd.is_empty() {
                    // 已存在：只提示、不入列（`nvim` / `NVIM` / `D:\x\nvim.exe` 同义）。
                    self.status = Some(format!("命令已存在，不重复添加: {cmd}"));
                }
            }
        });
        // 边输边对比已有配置：同一条命令再输一遍时就地标黄，省得点了没反应。
        let typed = self.settings_new_command.trim().to_string();
        if !typed.is_empty() && self.has_tui_command(&typed, None) {
            ui.label(
                RichText::new(format!("⚠ 已存在（{typed}），不会重复添加"))
                    .color(ui_warn(ui))
                    .small(),
            );
        }
ui.label(
            RichText::new("示例: nvim / lazygit / htop / cmd / bash")
                .weak()
                .small(),
        );
        ui.horizontal(|ui| {
            if ui
                .button("↺ 自动补齐")
                .on_hover_text("按「工具更新路径」的查找顺序（本软件目录 → 配的路径 → PATH）扫 pi / opencode，找到的 exe 自动加进上面的启动命令列表；已有的可用命令不动，失效的旧路径就地替换")
                .clicked()
            {
                match self.auto_fill_tool_commands() {
                    Ok(msg) => self.status = Some(msg),
                    Err(e) => self.status = Some(format!("自动补齐失败: {e}")),
                }
            }
            ui.label(RichText::new("把工具更新路径里扫到的 pi / opencode 加进来").weak().small());
        });
        if dirty {
            self.config.settings.tui_command = self.settings_command.trim().to_string();
            self.config.settings.tui_commands = self.settings_commands.clone();
            self.save_config("设置已自动保存".to_string());
        }
    }

    /// 设置页折叠面板 2/3：工具更新路径（检查更新时到哪找 pi / opencode）。
    /// 安装/升级按钮不在这里，工具可装/可升时页顶的「更新区」会亮出来。
    fn tool_dirs_section_ui(&mut self, ui: &mut egui::Ui) {
        let scan = if self.config.settings.tool_search_path {
            "找不到时再扫 PATH"
        } else {
            "不扫 PATH"
        };
        let title = format!(
            "工具更新路径（{} 个位置 · {}）",
            self.settings_tool_dirs.len(),
            scan
        );
        let keep = self.open_settings_sec;
        if let Some(want_open) = Self::settings_section(
            ui,
            "settings_sec_tool_dirs",
            keep == Some("settings_sec_tool_dirs"),
            title,
            |ui| {
                self.tool_dirs_ui(ui);
            },
        ) {
            self.note_settings_sec_clicked(ui, "settings_sec_tool_dirs", want_open);
        }
    }

    /// 设置页折叠面板 3/3：供应商配置（页签 + 供应商/模型表），标题行显示当前
    /// 在配哪一套。安装/升级按钮不在这里，去「工具更新路径」末尾那一区。
    fn providers_section_ui(&mut self, ui: &mut egui::Ui) {
        // oh-my-pi 那张页签已隐藏（PROVIDER_TABS 里没它）：还停在它上面时（老记忆
        // / 老配置里就是 1）落回 pi，否则会显示出一块没有按钮被选中的供应商配置。
        if !PROVIDER_TABS.iter().any(|(_, tab)| *tab == self.model_settings_tab) {
            // 先把那张隐藏页签里未失焦的改名/数字编辑提交掉，别白丢。
            self.flush_provider_rename(self.model_settings_tab);
            self.flush_model_num_edit(self.model_settings_tab);
            self.model_settings_tab = 0;
        }
        let tab = PROVIDER_TABS
            .iter()
            .find(|(_, t)| *t == self.model_settings_tab)
            .map(|(name, _)| *name)
            .unwrap_or("pi");
        let title = format!("供应商配置（当前：{tab}）");
        let keep = self.open_settings_sec;
        if let Some(want_open) = Self::settings_section(
            ui,
            "settings_sec_providers",
            keep == Some("settings_sec_providers"),
            title,
            |ui| {
                self.providers_body_ui(ui);
            },
        ) {
            self.note_settings_sec_clicked(ui, "settings_sec_providers", want_open);
        }
    }

    /// 供应商配置区正文（折叠面板 3/3 的 body）：页签条 + 当前页签的供应商/模型表。
    fn providers_body_ui(&mut self, ui: &mut egui::Ui) {
        // 页签条（PROVIDER_TABS：pi / opencode，oh-my-pi 已隐藏）。窗口窄时自动换行。
        ui.horizontal_wrapped(|ui| {
            for (name, tab) in PROVIDER_TABS {
                if ui
                    .add(egui::Button::selectable(self.model_settings_tab == tab, name))
                    .clicked()
                    && self.model_settings_tab != tab
                {
                    // 切页签前提交原页签里未失焦的供应商改名/数字编辑（失焦事件只在字段被
                    // 渲染的帧里能捕捉，切页签的点击发生在对方页签渲染之前，会漏）避免丢失。
                    self.flush_provider_rename(self.model_settings_tab);
                    self.flush_model_num_edit(self.model_settings_tab);
                    self.model_settings_tab = tab;
                }
            }
        });
        self.model_settings_ui(ui, self.model_settings_tab);
    }

    /// 本程序自己的更新按钮组（下载新版本 / 取消下载 / 装完重启），只出现在设置页
    /// 顶部的更新横幅里（该横幅仅在需要下载时出现）。
    ///
    /// 状态栏右簇只留了「🔄 检查更新」（查有没有新版本，一键）；要下就得有个
    /// 不那么挤的地方点，否则长标签会挤掉右簇的深浅色按钮。状态栏消息里那条
    /// “发现新版本 …” 点一下就能跳到这块。
    fn self_update_buttons_ui(&mut self, ui: &mut egui::Ui) {
        // 下载中即使 update_latest 被重试消息清空（那条通道不携 tag）也要留着这一
        // 行：进度与「✕ 取消」都在这儿，没了就按不到停止。
        let tag = self
            .update_latest
            .clone()
            .or_else(|| self.downloading.then(String::new));
        if let Some(tag) = tag {
            if self.downloading {
                // 下载中：进度文字 + 取消。百分比就地刷在这一行（原先刷状态栏：
                // 每秒十余次把底部整行刷屏）。
                let pct = self
                    .dl_progress
                    .as_deref()
                    .map(|p| format!("  {p}"))
                    .unwrap_or_default();
                ui.label(
                    RichText::new(format!("⬇ 下载中… {tag}{pct}"))
                        .color(ui.visuals().widgets.inactive.text_color()),
                );
                if ui.button("✕ 取消").on_hover_text("取消当前下载").clicked() {
                    self.cancel_download
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    self.status = Some("正在取消下载…".to_string());
                }
            } else if ui
                .button(format!("⬇ 下载 {tag}"))
                .on_hover_text("自动下载新版本到当前目录，完成后替换旧版本")
                .clicked()
            {
                self.start_download(&tag);
            }
        }
        // 下载完成待重启：新 exe 已替换到当前路径，点击重启立刻生效。
        if self.update_done && ui
            .button("🔄 重启应用")
            .on_hover_text("新版本已下载并替换，点击重启使新版本生效")
            .clicked()
        {
            self.restart_app();
        }
    }

    /// 单个工具（pi / opencode）的安装/升级入口按钮，画在设置页**页顶的更新区**
    /// （本程序的新版本 + 工具安装/升级都收在那一块里）。四种情形的判定沿用状态栏
    /// （原代码整段搬过来，只把 `continue` 换成 `return`）：已装且有新版 → 「⬇ pi vX」；
    /// 没装 → 「⬇ 安装 pi」（tag 未知则点下去现查）；装在别处、本软件目录里没有 →
    /// 「⬇ 装 pi 到本软件目录」；拿不到可写目录 → 不画按钮。下载中 → 进度文字 +
    /// 「✕ 取消」（百分比就画在这一行，不占状态栏）。
    ///
    /// 为什么搬过来：装/升级是低频操作，却挤在状态栏最窄的一行里，字小、要点得准，
    /// 挤不下时还得横向滚才看全；而“有什么可更新”一次看完才是顺手的路径。搬走后
    /// 状态栏左段只剩消息，横向滚动那条兜底基本用不上（仍保留，以防消息被顶到
    /// 看不见）。
    fn tool_entry_button_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        let spec = &TOOL_SPECS[idx];
        // 先把 self.tools 里的值取出来：下面点按钮要 &mut self（start_tool_download）。
        let (downloading, latest, local, missing, dir) = {
            let t = &self.tools[idx];
            (
                t.downloading,
                t.latest.clone(),
                t.local.clone(),
                t.missing,
                t.install_dir.clone(),
            )
        };
        // 本软件同级目录里已经有一份？决定要不要再给「装到本软件目录」。
        let fresh_dir = fresh_tool_dir(spec);
        let fresh_present = fresh_dir
            .as_ref()
            .is_some_and(|d| d.join(spec.exe_name).is_file());
        if downloading {
            // 进度就地跟在按钮位后面（不再刷状态栏）。
            let pct = self.tools[idx]
                .progress
                .as_deref()
                .map(|p| format!("  {p}"))
                .unwrap_or_default();
            ui.label(
                RichText::new(format!("⬇ {} 下载中…{pct}", spec.label))
                    .color(ui.visuals().widgets.inactive.text_color()),
            );
            if ui
                .button("✕ 取消")
                .on_hover_text(format!("取消 {} 的下载", spec.label))
                .clicked()
            {
                self.tool_cancel[idx].store(true, Ordering::Relaxed);
                self.status = Some(format!("正在取消 {} 下载…", spec.label));
            }
            return;
        }
        // 按钮存在的四种情形：已装且有新版 / 未装但已拿到 tag /
        // 未装且 tag 未知（点下去时现查）/ **已装在别处、本软件目录
        // 里没有**（装一份进来）。后两种要求目录可用。
        let (label, tip, into_fresh) = match tool_entry_kind(
            latest.is_some() && !missing,
            missing,
            fresh_present,
            fresh_dir.as_ref().is_some_and(|d| !d.as_os_str().is_empty()),
        ) {
            ToolEntryKind::Update => {
                let tag = latest.clone().unwrap_or_default();
                let cur = if local.is_empty() { "未知".to_string() } else { local.clone() };
                (
                    format!("⬇ {} {tag}", spec.label),
                    format!(
                        "{label} 有新版本 {tag}（当前 {cur}）：点击从国内镜像源下载并替换 {exe}",
                        label = spec.label,
                        exe = spec.exe_name
                    ),
                    false,
                )
            }
            ToolEntryKind::InstallFresh if missing => {
                let dir_s = dir.to_string_lossy().into_owned();
                (
                    match &latest {
                        Some(tag) => format!("⬇ 安装 {} {tag}", spec.label),
                        None => format!("⬇ 安装 {}", spec.label),
                    },
                    format!(
                        "未检测到 {exe}（本软件同级目录 / 设置里的工具路径 / PATH 都没有）：点击自动下载并安装到 {dir_s}",
                        exe = spec.exe_name
                    ),
                    true,
                )
            }
            // 本机 PATH / 别的目录里有，但本软件同级目录里没有：
            // “检测到即已装”会让这种机器上一个按钮都没有，用户没
            // 办法把工具收进本软件目录（换机器、PATH 被改、全局
            // 安装被删就断供）。给一条“装到本软件目录”，装好后本
            // 软件目录这份优先被找到（查找顺序里它在最前），按钮自退。
            ToolEntryKind::InstallFresh => {
                let d_s = fresh_dir
                    .as_ref()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let cur = if local.is_empty() {
                    "未知".to_string()
                } else {
                    local.clone()
                };
                (
                    format!("⬇ 装 {} 到本软件目录", spec.label),
                    format!(
                        "本机在 {found} 找到 {label}（{cur}），但本软件同级目录里没有：点击另装一份到 {d_s}，之后检查更新以本软件目录这份为准",
                        found = dir.join(spec.exe_name).to_string_lossy(),
                        label = spec.label
                    ),
                    true,
                )
            }
            // 拿不到本软件目录（current_exe 失败）→ 无处可装，不给假入口
            ToolEntryKind::None => return,
        };
        if into_fresh {
            if fresh_dir.as_ref().is_none_or(|d| d.as_os_str().is_empty()) {
                return;
            }
        } else if dir.as_os_str().is_empty() {
            return; // 拿不到安装目录 → 无处可装，不给假入口
        }
        if ui.button(label).on_hover_text(tip).clicked() {
            self.start_tool_download(idx, into_fresh);
        }
    }

    /// 折叠面板通用外壳：粗体标题（带摘要）+ 展开才画的 body，**三个分区互斥**
    /// （同一时刻最多只展开一块）。
    ///
    /// **互斥的唯一执行点**：开合只认 `force_open`（= `open_settings_sec` 说的
    /// 「当前该开着的那块」），每帧都用 `CollapsingHeader::open(Some(..))` 强制给
    /// header。所以哪怕底层 `CollapsingState` 里同时存着两个 true（老记忆、手工改
    /// memory），这一帧也只会画出一块——不再依赖「点开自己再去关别人」那种跨控件
    /// 改状态的时序（那种写法一旦 id 口径对不上就会失效）。
    ///
    /// 点标题只回报「这一帧被点了」（`Some(want_open)` = 想切成开还是关），真正的
    /// 开合留给下一帧由调用方改 `open_settings_sec` 统一决定：不在被点的那一帧里
    /// 抢着改状态，就没有「先开的还没关、后开的又开了」的缝。三段都收起也允许
    /// （再点一次当前那块即可），这样「全收起」仍是可达状态。
    ///
    /// 收起时要把展开动画**直接归零**：egui 的收起动画会在其后 ~0.2s 里继续把正文
    /// 画出来（`show_body_unindented` 按 openness 裁剪着画），而本软件锁 10 FPS，
    /// 那就是整整一帧「点开的和刚收的都在」——正是「能同时展开两个」的观感。归零后
    /// 收起是硬切，展开动画只留给刚点开的那一块（此时别的块已归零，不会有第二个）。
    ///
    /// 正文只在 `force_open` 时才会被调用，里面那些输入框 / 拖动排序自然一起停用，
    /// 不会出现「看不见却能改」的幽灵控件。body 缩进一级（`show` 自带），里面是垂直
    /// 流，宽度照旧铺满。
    ///
    /// 注意它是关联函数（不带 &mut self）：body 闭包要借用 self，签名里再带
    /// &mut self 就双重可变借用了。
    fn settings_section(
        ui: &mut egui::Ui,
        id_salt: &'static str,
        force_open: bool,
        title: String,
        body: impl FnOnce(&mut egui::Ui),
    ) -> Option<bool> {
        if !force_open {
            // animation_time = 0.0 → 立刻归零（egui 内部除零有 is_finite 兜底）。
            ui.ctx()
                .animate_bool_with_time(Self::settings_section_id(ui, id_salt), false, 0.0);
        }
        let resp = egui::CollapsingHeader::new(RichText::new(title).strong())
            .id_salt(id_salt)
            // 开合交给 force_open，header 自己不再按点击 toggle（互斥只认 force_open；
            // 点击只用来回报 want_open）。
            .open(Some(force_open))
            .show(ui, |ui| {
                ui.add_space(4.0);
                body(ui);
                ui.add_space(4.0);
            });
        // header_response.clicked() 是「这一帧点在 header 上」，比 fully_open()
        // 及时（后者要等展开动画播完，10 FPS 下慢半拍）。
        resp.header_response.clicked().then(|| !force_open)
    }

    /// 记下刚刚被点的折叠块：want_open = true → 它成为唯一展开项；点的是当前展开的
    /// 那一块（want_open = false）→ 全关（手风琴就该一块都不留）。下一帧其余块就被
    /// `settings_section` 的 force 收掉。状态直接改字段，动画得自己催一帧。
    fn note_settings_sec_clicked(&mut self, ui: &egui::Ui, id_salt: &'static str, want_open: bool) {
        self.open_settings_sec = want_open.then_some(id_salt);
        Self::save_open_settings_sec(ui.ctx(), self.open_settings_sec);
        ui.ctx().request_repaint();
    }

    /// 「当前展开哪一块」的唯一真相存在哪儿：egui 的 persisted data（跟折叠状态
    /// 一样跨重启）。用 `Option<String>`：无记录 = 从没展开过（视为全收起）。
    const OPEN_SEC_KEY: &'static str = "settings_open_sec";

    fn save_open_settings_sec(ctx: &egui::Context, sec: Option<&'static str>) {
        // 值的类型是 `Option<String>`（存 `None` = 记着“全收起”），与读取端的
        // `get_persisted` 泛型参数一致：`get_persisted::<T>` 返回 `Option<T>`，所以
        // `let raw: Option<Option<String>> = …get_persisted(…)` 里的 T 正是
        // `Option<String>`。类型不一致 egui 会当成两个 key（持久化按 TypeId 分桶）。
        ctx.data_mut(|d| {
            d.insert_persisted(
                egui::Id::new(Self::OPEN_SEC_KEY),
                sec.map(|s| s.to_string()),
            )
        });
    }

    /// 读回展开状态：`None` = 从没展开过（首次进设置页）；`Some(None)` = 记着
    /// “全收起”；`Some(Some(id))` = 记着哪块。记录里的 id 已不存在（老版本遗留）
    /// 当全收起。
    ///
    /// `get_persisted::<T>` 返回的是 `Option<T>`：把结果标注成
    /// `Option<Option<String>>` 就等价于 T = `Option<String>`，外层 None = 没这个 key。
    fn load_open_settings_sec(ctx: &egui::Context) -> Option<Option<&'static str>> {
        // persisted 数据的读取也要走 data_mut（get_persisted 要 &mut self）。
        let raw: Option<Option<String>> = ctx
            .data_mut(|d| d.get_persisted(egui::Id::new(Self::OPEN_SEC_KEY)));
        raw.map(|sec| sec.and_then(|s| SETTINGS_SEC_IDS.iter().copied().find(|id| *id == s)))
    }

    /// 启动命令是否已存在（按 config::tui_command_key 等价判重，大小写/`.exe`
    /// 后缀/路径写法不同均视为同一条）。skip_idx = 改名时跳过自己那一行。
    fn has_tui_command(&self, cmd: &str, skip_idx: Option<usize>) -> bool {
        let key = config::tui_command_key(cmd);
        if key.is_empty() {
            return false;
        }
        self.settings_commands
            .iter()
            .enumerate()
            .any(|(i, c)| Some(i) != skip_idx && config::tui_command_key(c) == key)
    }

    /// 装完工具后的本地状态刷新：**不联网**（拿 tag 那部分仍交给「检查更新」），
    /// 只重新定位 exe + 读一次 `--version`。
    ///
    /// 为什么装完要刷一遍：状态栏那个「⬇ 安装 / ⬇ pi vX」按钮是**上次检查**
    /// 的快照。装好 opencode 之后，pi 的状态还停在那次检查的那一刻——中间
    /// 用户自己装了 pi、或改了工具路径，按钮就跟磁盘现状脱节了（明明装好还
    /// 提示安装，或反过来少了一个下载入口）。所以 Done 里就地再定位一次，
    /// 保证每个工具的按钮都对得上现状。
    fn refresh_tool_presence(&mut self) {
        let dirs = self.tool_search_dirs();
        let use_path = self.config.settings.tool_search_path;
        for idx in 0..TOOL_SPECS.len() {
            if self.tools[idx].downloading {
                continue; // 装到一半别去动它
            }
            let spec = &TOOL_SPECS[idx];
            match find_tool_exe(spec, &dirs, use_path) {
                Some(exe) => {
                    let install_dir = exe
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from("."));
                    let local = local_version_with_floor(
                        &local_tool_version(&exe),
                        self.tools[idx].installed_tag.as_deref(),
                    );
                    self.tools[idx].local = local;
                    self.tools[idx].install_dir = install_dir;
                    if self.tools[idx].missing {
                        // 在我们下载期间被装上了：“未安装”作废，不再提示安装。
                        self.tools[idx].missing = false;
                        self.tools[idx].latest = None;
                    }
                }
                None => {
                    // 真的没有：只给「⬇ 安装」（版本号点下去现查），安装目录退回
                    // “软件同级目录”那个可写位置，拿不到就不给假入口。
                    self.tools[idx].missing = true;
                    self.tools[idx].latest = None;
                    self.tools[idx].local = String::new();
                    self.tools[idx].install_dir =
                        fresh_tool_dir(spec).unwrap_or_else(|| self.tools[idx].install_dir.clone());
                }
            }
        }
    }

    /// 设置页的「启动命令 / 工具更新路径」是**快照**（用户可能正在这页上编辑，
    /// 不能每帧被配置覆盖），但快照也得在「配置被本程序别处改过」时热更新：
    /// 比如刚在状态栏自动装好 opencode，Done 里往 tui_commands 追加了一条，
    /// 此时设置页已经开着，不同步的话用户看到的还是旧列表（像是没生效），
    /// 得关掉重开才突然出现。用内容比对当变更标记，不为它给 Config 加字段。
    fn sync_settings_snapshot(&mut self) {
        if self.config.settings.tui_commands != self.settings_commands {
            self.settings_commands = self.config.settings.tui_commands.clone();
        }
        if self.config.settings.tool_paths != self.settings_tool_dirs {
            self.settings_tool_dirs = self.config.settings.tool_paths.clone();
        }
        // 选中项：配置里的 tui_command 才是“用户正在用的那条”，别处改了
        // （首配默认命令、删掉当前项）也得跟上。注意只在它仍存在于列表时
        // 同步，否则会把“列表里没有的当前命令”硬拽成空。
        let tui_command = self.config.settings.tui_command.clone();
        if tui_command != self.settings_command
            && self.settings_commands.iter().any(|c| c == &tui_command)
        {
            self.settings_command = tui_command;
        }
    }

    /// 「启动命令」列表里能被自动安装的绝对路径顶替的那一条下标：与新装 exe
    /// 同义（tui_command_key 相同）且**能整体替换**的条目。
    ///
    /// 能整体替换 = 带路径的（可含空格，整条即路径）或不带参数的裸命令名；
    /// `pi --foo` 这种带参数的替换掉会丢用户参数，不动它（只会被追加一条）。
    /// 纯函数，便于单测。
    fn replaceable_command_idx(list: &[String], key: &str) -> Option<usize> {
        list.iter().position(|c| {
            if config::tui_command_key(c) != key {
                return false;
            }
            let t = c.trim().trim_matches('"');
            t.contains('\\') || t.contains('/') || t.split_whitespace().count() == 1
        })
    }

    /// 启动命令条目现在还能不能用（真能跑起来吗）：带路径的看文件在不在，裸
    /// 命令名（如 `pi`）扫 PATH 找同名 exe。两者都没命中 = 死命令。
    fn tui_command_usable(cmd: &str) -> bool {
        let t = cmd.trim().trim_matches('"').trim();
        if t.is_empty() {
            return false;
        }
        if t.contains('\\') || t.contains('/') {
            return std::path::Path::new(t).is_file();
        }
        let name = t.split_whitespace().next().unwrap_or(t);
        let exe = if name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe") {
            name.to_string()
        } else {
            format!("{name}.exe")
        };
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&exe).is_file()))
    }

/// 工具 exe 路径并进「启动命令」列表（幂等 + 自愈）。
    ///
    /// `cmd` 为空 / 等价键为空（写不出可比对的名字）时一律不动列表，只回报
    /// Kept——空路径塞进配置只会得到一条永远起不来的死命令。
fn merge_tui_command(list: &mut Vec<String>, cmd: &str, usable: fn(&str) -> bool) -> MergeHow {
        let cmd = cmd.trim();
        let key = config::tui_command_key(cmd);
        if key.is_empty() {
            return MergeHow::Kept;
        }
        let same = list.iter().position(|c| config::tui_command_key(c) == key);
        match same {
            Some(i) if usable(&list[i]) => MergeHow::Kept,
            Some(i) if Self::replaceable_command_idx(list, &key) == Some(i) => {
                list[i] = cmd.to_string();
                MergeHow::Replaced
            }
            _ => {
                list.push(cmd.to_string());
                MergeHow::Added
            }
        }
    }

    /// 工具刚自动装好后把它写进「启动命令」列表：点完「⬇ 安装」就能直接用它
    /// 启动页签，不必再去设置页手敲一遍路径。幂等 + 自愈：已有等价的**可用**
    /// 命令（`nvim` / `D:\x\nvim.exe` 同义）就不动；已有等价但**跑不起来**的
    /// 命令（死路径，或本机没装的裸名 `pi`）就地换成刚装好的绝对路径，不在列表
    /// 里堆死条目；一条都没有则追加。
    /// 不动 `tui_command`（当前选中的启动命令）——那是用户的默认选择，不替他改。
    /// 返回给状态栏的一句话；Err = 落盘失败。
    fn auto_configure_installed_tool(&mut self, exe: &str) -> Result<String, String> {
        let cmd = exe.trim();
        if cmd.is_empty() {
            return Err("安装路径为空".to_string());
        }
        let mut list = self.settings_commands.clone();
        let how = Self::merge_tui_command(&mut list, cmd, Self::tui_command_usable);
        self.commit_tui_commands(list);
        Ok(how.to_string())
    }

    /// 设置页「↺ 自动补齐」：按「工具更新路径」那套查找顺序（本软件目录 → 配置
    /// 路径 → PATH）扫一遍 pi / opencode，把找到的 exe 补进「启动命令」列表——
    /// 已装好的工具直接变成可选项，不用手敲绝对路径。与安装完成后的自动写入
    /// 共用同一套合并规则（幂等：已有的可用命令不动，失效的就地替换）。
    ///
    /// 不动用户选中的 `tui_command`（除非它指的就是被替换掉的那条，见
    /// [`Self::commit_tui_commands`]）。找不到任何工具时也不落盘（列表没变）。
    /// 返回给状态栏的一句话；Err = 落盘失败。
    fn auto_fill_tool_commands(&mut self) -> Result<String, String> {
        let dirs = self.tool_search_dirs();
        let use_path = self.config.settings.tool_search_path;
        let mut list = self.settings_commands.clone();
        let mut added: Vec<String> = Vec::new();
        let mut kept: Vec<String> = Vec::new();
        for spec in TOOL_SPECS {
            let Some(exe) = find_tool_exe(spec, &dirs, use_path) else {
                continue;
            };
            let cmd = exe.to_string_lossy().into_owned();
            match Self::merge_tui_command(&mut list, &cmd, Self::tui_command_usable) {
                MergeHow::Kept => kept.push(spec.label.to_string()),
                MergeHow::Replaced => added.push(format!("{}（已替换失效旧命令）", spec.label)),
                MergeHow::Added => added.push(spec.label.to_string()),
            }
        }
        if list != self.settings_commands {
            self.commit_tui_commands(list);
        }
        Ok(match (added.is_empty(), kept.is_empty()) {
            // 一个都没扫到：多半是工具路径配错或压根没装，如实说，别谎报成功。
            (true, true) => format!(
                "在工具更新路径{}里没找到 pi / opencode，未补齐",
                if use_path { " 与 PATH" } else { "" }
            ),
            (true, false) => format!("启动命令里已有：{}", kept.join("、")),
            (false, false) => format!(
                "已补齐启动命令：{}（{} 已在列表）",
                added.join("、"),
                kept.join("、")
            ),
            (false, true) => format!("已补齐启动命令：{}", added.join("、")),
        })
    }

    /// 把合并后的启动命令列表写回快照与配置并落盘（自动补齐 / 自动安装共用）。
    ///
    /// 被替换的条目若正是当前选中的那条，选中项按等价键跟到列表里的新写法——
    /// 否则列表里再没有一条与 `settings_command` 相等，UI 上会变成“未选”，
    /// 而用户选的其实是同一个工具。键对不上（跨工具）才不动，那是改他的默认。
    fn commit_tui_commands(&mut self, list: Vec<String>) {
        let key = config::tui_command_key(&self.settings_command);
        if !key.is_empty()
            && !list.iter().any(|c| c == &self.settings_command)
            && let Some(cur) = list.iter().find(|c| config::tui_command_key(c) == key).cloned()
        {
            self.settings_command = cur.clone();
            self.config.settings.tui_command = cur;
        }
        self.settings_commands = list.clone();
        self.config.settings.tui_commands = list;
        if let Err(e) = config::save(&self.config) {
            self.config_save_failed = true;
            self.status = Some(format!("保存配置失败: {e}"));
            return;
        }
        self.config_save_failed = false;
        self.last_config_save = std::time::Instant::now();
    }

    /// 设置页里的「工具更新路径」区：配置「检查更新」到哪里找 pi / opencode。
    /// 默认项（本软件同级目录下的 pi / opencode）启动时由 `current_exe` 自动
    /// 写进配置，跨机器各自一份、**不硬编码**；用户可追加/删除别的位置
    /// （exe 完整路径或目录均可），并决定是否再扫 PATH。改动自动保存。
    ///
    /// 这是折叠面板 2/3 的正文：标题（位置数 / 扫不扫 PATH）在
    /// `tool_dirs_section_ui` 里，这里只管内容。
    fn tool_dirs_ui(&mut self, ui: &mut egui::Ui) {
        let default_dir = software_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "(未知，取不到本软件目录)".to_string());
        ui.label(
            RichText::new(format!(
                "默认查本软件所在目录（{default_dir}）：同级目录里有 pi / opencode 就出现下载按钮，点一下直接装到那里；再查下面配的路径（exe 完整路径或目录均可，目录里也试 pi\\pi.exe），最后{}. 不存在的项不显示按钮。",
                if self.config.settings.tool_search_path {
                    "扫 PATH"
                } else {
                    "不扫 PATH"
                }
            ))
            .weak()
            .small(),
        );
        let mut dirty = false;
        let mut remove_at: Option<usize> = None;
        for i in 0..self.settings_tool_dirs.len() {
            let d = self.settings_tool_dirs[i].clone();
            let exists = PathBuf::from(&d).exists();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!(
                    "{} {d}",
                    if exists { "✅" } else { "⬜" }
                )));
                if ui.small_button("移除").on_hover_text("从查找路径里移除").clicked() {
                    remove_at = Some(i);
                }
                if ui
                    .small_button("打开")
                    .on_hover_text("在资源管理器中打开（不存在则打开所在目录）")
                    .clicked()
                {
                    let p = PathBuf::from(&d);
                    let target = if p.is_dir() {
                        p
                    } else {
                        p.parent().map(|x| x.to_path_buf()).unwrap_or(p)
                    };
                    self.open_explorer(target);
                }
            });
        }
        if let Some(i) = remove_at {
            self.settings_tool_dirs.remove(i);
            dirty = true;
        }
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.settings_new_tool_dir)
                    .desired_width(260.0)
                    .hint_text("路径，如 D:\\Agent\\pi 或 D:\\Agent\\pi.exe"),
            );
            if ui
                .button("浏览目录…")
                .on_hover_text("选择 pi / opencode 所在目录")
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_title("选择 pi / opencode 所在目录")
                    .pick_folder()
            {
                self.settings_new_tool_dir = path.to_string_lossy().to_string();
            }
            if ui
                .button("选 exe…")
                .on_hover_text("直接选 pi.exe / opencode.exe")
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_title("选择 pi / opencode 可执行文件")
                    .add_filter("可执行文件", &["exe"])
                    .pick_file()
            {
                self.settings_new_tool_dir = path.to_string_lossy().to_string();
            }
            let clicked = ui.button("添加").clicked();
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if clicked || enter {
                let d = self.settings_new_tool_dir.trim().to_string();
                if !d.is_empty() && !self.settings_tool_dirs.contains(&d) {
                    self.settings_tool_dirs.push(d);
                    self.settings_new_tool_dir.clear();
                    dirty = true;
                }
            }
        });
        if ui
            .button("↺ 补齐同级目录默认项")
            .on_hover_text("把本软件同级目录下的 pi / opencode 路径写回配置")
            .clicked()
        {
            let mut cfg = self.config.clone();
            if fill_default_tool_paths(&mut cfg) {
                self.config.settings.tool_paths = cfg.settings.tool_paths;
                self.settings_tool_dirs = self.config.settings.tool_paths.clone();
                dirty = true;
            }
        }
        let mut use_path = self.config.settings.tool_search_path;
        if ui
            .checkbox(&mut use_path, "找不到时再扫 PATH")
            .on_hover_text("关闭后只看本软件目录 + 上面配的目录")
            .changed()
        {
            dirty = true;
        }
        if dirty {
            self.config.settings.tool_paths = self.settings_tool_dirs.clone();
            self.config.settings.tool_search_path = use_path;
            self.save_config("设置已自动保存".to_string());
        }
    }

    /// context/max 输入框按 k 显示（1000 → 1k），落盘仍是原始数值。
    fn fmt_cap_k(v: u64) -> String {
        let (q, r) = (v / 1000, v % 1000);
        if r == 0 {
            return format!("{q}k");
        }
        let frac = format!("{r:03}").trim_end_matches('0').to_string();
        format!("{q}.{frac}k")
    }

    /// 带 k/K 后缀按 k 解析；裸数字按原值解析（兼容直接粘贴原始数值）。
    fn parse_cap_k(s: &str) -> Option<u64> {
        let s = s.trim();
        let (num, scale) = match s.strip_suffix(|c: char| c == 'k' || c == 'K') {
            Some(num) => (num.trim(), 1_000.0),
            None => (s, 1.0),
        };
        let n: f64 = num.parse().ok()?;
        if !n.is_finite() || n < 0.0 || n * scale > u64::MAX as f64 {
            return None;
        }
        Some((n * scale).round() as u64)
    }

    /// provider/models 编辑表单（pi / oh-my-pi 共用），返回是否有改动。
    fn provider_list_ui(
        ui: &mut egui::Ui,
        tab: usize,
        name_edit: &mut Option<(usize, String, String)>,
        num_edit: &mut Option<(usize, String, usize, String, String)>,
        models: &mut config::ModelsConfig,
    ) -> bool {
        let mut dirty = false;
        // 名称编辑缓冲只对当前页签、仍存在的键有效；键被删掉后丢弃。
        // （切到别的页签不清空：那只代表该页签本轮没渲染，缓冲仍在，由切页签处 flush。）
        if let Some((t, k, _)) = name_edit.as_ref() {
            if *t == tab && !models.providers.contains_key(k) {
                *name_edit = None;
            }
        }
        // 数字编辑缓冲同理：供应商/模型行被删除后丢弃，切页签不清。
        if let Some((t, k, i, _, _)) = num_edit.as_ref() {
            let stale = *t != tab
                || models.providers.get(k).map_or(true, |p| p.models.get(*i).is_none());
            if stale {
                *num_edit = None;
            }
        }
        let keys: Vec<String> = models.providers.keys().cloned().collect();
        let mut provider_remove: Option<String> = None;
        let mut provider_rename: Option<(String, String)> = None;
        for key in &keys {
            if let Some(provider) = models.providers.get_mut(key) {
                // 正在编辑该供应商名：沿用缓冲，避免每敲一个字就把行重建导致丢焦点；
                // 否则回填当前键。
                let editing = match name_edit.as_ref() {
                    Some((t, k, _)) => *t == tab && *k == *key,
                    None => false,
                };
                let mut key_name = if editing {
                    name_edit.as_ref().unwrap().2.clone()
                } else {
                    key.clone()
                };
                let mut commit_name = false;
                ui.indent(key, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("供应商:");
                        let resp = ui
                            .add(egui::TextEdit::singleline(&mut key_name).desired_width(120.0));
                        if resp.changed() {
                            // 只更新缓冲不重命名：重命名延迟到失焦才提交（避免每次输入就失焦/落盘）。
                            *name_edit = Some((tab, key.clone(), key_name.clone()));
                        }
                        if resp.lost_focus() {
                            commit_name = true;
                        }
                        if ui.small_button("删除供应商").clicked() {
                            provider_remove = Some(key.clone());
                        }
                    });
                    if commit_name {
                        let new = key_name.trim().to_string();
                        if new.is_empty() || new == *key {
                            // 空名/未变：保留缓冲供继续修改，不落盘。
                            *name_edit = Some((tab, key.clone(), key_name.clone()));
                        } else {
                            provider_rename = Some((key.clone(), new));
                            *name_edit = None;
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("baseUrl:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut provider.base_url)
                                    .desired_width(320.0),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("apiKey:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut provider.api_key)
                                    .desired_width(320.0),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                    });
                    // models 列表
                    let mut model_remove: Option<usize> = None;
                    for (mi, model) in provider.models.iter_mut().enumerate() {
                        // context/max 数字编辑缓冲：正在编辑本行则沿用缓冲，失焦才写回，
                        // 避免清空后重打把旧值拼接出新数值。
                        let editing_num = matches!(
                            num_edit.as_ref(),
                            Some((t, k, i, _, _)) if *t == tab && *k == *key && *i == mi
                        );
                        let mut ctx_buf = if editing_num {
                            num_edit.as_ref().unwrap().3.clone()
                        } else {
                            Self::fmt_cap_k(model.context_window)
                        };
                        let mut max_buf = if editing_num {
                            num_edit.as_ref().unwrap().4.clone()
                        } else {
                            Self::fmt_cap_k(model.max_tokens)
                        };
                        let mut commit_ctx = false;
                        let mut commit_max = false;
                        ui.horizontal(|ui| {
                            ui.label(format!("模型[{}]:", mi));
                            ui.label("id:");
                            if ui
                                .add(
                                    egui::TextEdit::singleline(&mut model.id).desired_width(60.0),
                                )
                                .changed()
                            {
                                dirty = true;
                            }
                            ui.label("name:");
                            if ui
                                .add(
                                    egui::TextEdit::singleline(&mut model.name)
                                        .desired_width(100.0),
                                )
                                .changed()
                            {
                                dirty = true;
                            }
                            ui.label("context:");
                            let resp_ctx = ui.add(
                                egui::TextEdit::singleline(&mut ctx_buf).desired_width(80.0),
                            );
                            if resp_ctx.changed() {
                                *num_edit = Some((
                                    tab,
                                    key.clone(),
                                    mi,
                                    ctx_buf.clone(),
                                    max_buf.clone(),
                                ));
                            }
                            if resp_ctx.lost_focus() {
                                commit_ctx = true;
                            }
                            ui.label("max:");
                            let resp_max = ui.add(
                                egui::TextEdit::singleline(&mut max_buf).desired_width(80.0),
                            );
                            if resp_max.changed() {
                                *num_edit = Some((
                                    tab,
                                    key.clone(),
                                    mi,
                                    ctx_buf.clone(),
                                    max_buf.clone(),
                                ));
                            }
                            if resp_max.lost_focus() {
                                commit_max = true;
                            }
                            if ui.small_button("删除模型").clicked() {
                                model_remove = Some(mi);
                            }
                        });
                        // 失焦提交：解析成功才写回；失败则丢缓冲、字段回显原值。
                        if commit_ctx {
                            if let Some(v) = Self::parse_cap_k(&ctx_buf) {
                                model.context_window = v;
                                dirty = true;
                            }
                            if editing_num {
                                *num_edit = None;
                            }
                        }
                        if commit_max {
                            if let Some(v) = Self::parse_cap_k(&max_buf) {
                                model.max_tokens = v;
                                dirty = true;
                            }
                            if editing_num {
                                *num_edit = None;
                            }
                        }
                    }
                    if let Some(mi) = model_remove {
                        provider.models.remove(mi);
                        dirty = true;
                    }
                    if ui.button("+ 添加模型").clicked() {
                        provider.models.push(config::ModelEntry::default());
                        dirty = true;
                    }
                });
            }
        }
        if let Some(key) = provider_remove {
            models.providers.remove(&key);
            dirty = true;
        }
        if let Some((old, new)) = provider_rename {
            if !new.is_empty()
                && new != old
                && !models.providers.contains_key(&new)
                && let Some(entry) = models.providers.remove(&old)
            {
                models.providers.insert(new, entry);
                dirty = true;
            } else {
                // 重名冲突等：恢复编辑缓冲，保留用户输入供修改。
                *name_edit = Some((tab, old, new));
            }
        }
        if ui.button("+ 添加供应商").clicked() {
            let mut n = 1;
            while models.providers.contains_key(&n.to_string()) {
                n += 1;
            }
            models.providers.insert(n.to_string(), config::ProviderEntry::default());
            dirty = true;
        }
        dirty
    }

    /// 提交某个页签里未落盘的供应商改名（切页签时调用；失焦提交走 provider_list_ui）。
    /// 改名无效/重名冲突时保留编辑缓冲供用户修正。
    fn flush_provider_rename(&mut self, tab: usize) {
        let Some((t, old, new)) = self.provider_name_edit.take() else {
            return;
        };
        if t != tab {
            self.provider_name_edit = Some((t, old, new));
            return;
        }
        let new = new.trim().to_string();
        let ok = if t == 0 {
            if new.is_empty() || new == old || self.pi_models.providers.contains_key(&new) {
                false
            } else if let Some(entry) = self.pi_models.providers.remove(&old) {
                self.pi_models.providers.insert(new.clone(), entry);
                config::save_pi_models(&self.pi_models).is_ok()
            } else {
                false
            }
        } else {
            if new.is_empty() || new == old || self.omp_models.providers.contains_key(&new) {
                false
            } else if let Some(entry) = self.omp_models.providers.remove(&old) {
                self.omp_models.providers.insert(new.clone(), entry);
                config::save_omp_models(&self.omp_models).is_ok()
            } else {
                false
            }
        };
        if !ok {
            // 改名无效/重名冲突/删除失败：保留编辑缓冲供用户修正。
            self.provider_name_edit = Some((t, old, new));
        }
    }

    /// 切页签时提交未失焦的模型 context/max 数字编辑（与改名同一漏帧问题）。
    fn flush_model_num_edit(&mut self, tab: usize) {
        let Some((t, key, idx, ctx, max)) = self.model_num_edit.take() else {
            return;
        };
        if t != tab {
            self.model_num_edit = Some((t, key, idx, ctx, max));
            return;
        }
        let provider = if t == 0 {
            self.pi_models.providers.get_mut(&key)
        } else {
            self.omp_models.providers.get_mut(&key)
        };
        let Some(provider) = provider else {
            return; // 供应商已删除：丢弃缓冲
        };
        let Some(model) = provider.models.get_mut(idx) else {
            return; // 模型行已删：丢弃缓冲
        };
        let mut applied = false;
        if let Some(v) = Self::parse_cap_k(&ctx) {
            model.context_window = v;
            applied = true;
        }
        if let Some(v) = Self::parse_cap_k(&max) {
            model.max_tokens = v;
            applied = true;
        }
        if applied {
            let res = if t == 0 {
                config::save_pi_models(&self.pi_models)
            } else {
                config::save_omp_models(&self.omp_models)
            };
            if let Err(e) = res {
                self.status = Some(format!("供应商配置保存失败: {e}"));
            }
        }
    }

    /// 模型配置页签内容：0=pi，1=oh-my-pi，2=opencode。
    fn model_settings_ui(&mut self, ui: &mut egui::Ui, tab: usize) {
        match tab {
            0 => {
                ui.label(RichText::new("pi 供应商配置").strong());
                ui.label(
                    RichText::new(format!("路径: {}", config::pi_models_path().display()))
                        .weak()
                        .small(),
                );
                if Self::provider_list_ui(
                    ui,
                    0,
                    &mut self.provider_name_edit,
                    &mut self.model_num_edit,
                    &mut self.pi_models,
                ) && let Err(e) = config::save_pi_models(&self.pi_models)
                {
                    self.status = Some(format!("pi 配置保存失败: {e}"));
                }
            }
            1 => {
                ui.label(RichText::new("oh-my-pi 供应商配置").strong());
                ui.label(
                    RichText::new(format!("路径: {}", config::omp_models_path().display()))
                        .weak()
                        .small(),
                );
                if Self::provider_list_ui(
                    ui,
                    1,
                    &mut self.provider_name_edit,
                    &mut self.model_num_edit,
                    &mut self.omp_models,
                ) && let Err(e) = config::save_omp_models(&self.omp_models)
                {
                    self.status = Some(format!("oh-my-pi 配置保存失败: {e}"));
                }
            }
            _ => self.opencode_settings_ui(ui),
        }
    }

    /// opencode 供应商配置页签（页签 2）。与 pi/omp 的 schema 不同：provider 是
    /// `npm` + `options.baseURL` + `models.<id>` map，故单独一套表单。
    /// 写回只 patch provider 子树（见 config::save_opencode_providers）。
    fn opencode_settings_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("opencode 供应商配置").strong());
        ui.label(
            RichText::new(format!("路径: {}", config::opencode_config_path().display()))
                .weak()
                .small(),
        );
        if let Some(err) = self.opencode_load_err.clone() {
            // 解析不了（jsonc 注释等）就不给编辑入口：宁可让人手改，也不能
            // 把注释和本程序不认识的字段洗掉。
            ui.colored_label(
                egui::Color32::from_rgb(230, 160, 60),
                format!("读取失败，已停用编辑（不会改动原文件）: {err}"),
            );
            return;
        }
        if !self.opencode_default_model.is_empty() {
            ui.label(
                RichText::new(format!(
                    "当前默认模型: {}（本程序不改这一项）",
                    self.opencode_default_model
                ))
                .weak()
                .small(),
            );
        }
        let mut dirty = false;
        let n = self.opencode_models.providers.len();
        // 删除一律放到循环外执行：循环里直接 remove(i) 会让后续下标越界（panic）。
        let mut provider_remove: Option<usize> = None;
        for i in 0..n {
            ui.indent(format!("provider[{i}]"), |ui| {
                ui.horizontal(|ui| {
                    ui.label("供应商 id:");
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.opencode_models.providers[i].id)
                                .desired_width(120.0),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                    ui.label("name:");
                    if ui
                        .add(
                            egui::TextEdit::singleline(
                                &mut self.opencode_models.providers[i].name,
                            )
                            .desired_width(120.0),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                    if ui.small_button("删除供应商").clicked() {
                        provider_remove = Some(i);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("npm:");
                    if ui
                        .add(
                            egui::TextEdit::singleline(
                                &mut self.opencode_models.providers[i].npm,
                            )
                            .desired_width(260.0)
                            .hint_text("@ai-sdk/openai-compatible"),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("baseURL:");
                    if ui
                        .add(
                            egui::TextEdit::singleline(
                                &mut self.opencode_models.providers[i].base_url,
                            )
                            .desired_width(320.0),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("apiKey:");
                    if ui
                        .add(
                            egui::TextEdit::singleline(
                                &mut self.opencode_models.providers[i].api_key,
                            )
                            .desired_width(320.0),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                });
                let mut model_remove: Option<usize> = None;
                let n_models = self.opencode_models.providers[i].models.len();
                for mi in 0..n_models {
                    ui.horizontal(|ui| {
                        ui.label("模型 id:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(
                                    &mut self.opencode_models.providers[i].models[mi].id,
                                )
                                .desired_width(120.0),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                        ui.label("name:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(
                                    &mut self.opencode_models.providers[i].models[mi].name,
                                )
                                .desired_width(160.0),
                            )
                            .changed()
                        {
                            dirty = true;
                        }
                        if ui.small_button("删除模型").clicked() {
                            model_remove = Some(mi);
                        }
                    });
                }
                if let Some(mi) = model_remove {
                    self.opencode_models.providers[i].models.remove(mi);
                    dirty = true;
                }
                if ui.button("+ 添加模型").clicked() {
                    self.opencode_models.providers[i].models.push(config::OcModel {
                        id: String::new(),
                        name: String::new(),
                    });
                    dirty = true;
                }
            });
        }
        if let Some(i) = provider_remove {
            self.opencode_models.providers.remove(i);
            dirty = true;
        }
        // 默认模型引用的供应商被删掉→ opencode 启动时找不到模型（顶层 model 本程序不改，只提醒）。
        let want = self
            .opencode_default_model
            .split('/')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if !want.is_empty()
            && !self.opencode_models.providers.iter().any(|p| p.id.trim() == want)
        {
            ui.colored_label(
                egui::Color32::from_rgb(230, 160, 60),
                format!(
                    "默认模型 {} 引用的供应商已被删除，opencode 可能启动失败（顶层 model 请自行改）",
                    self.opencode_default_model
                ),
            );
        }
        if ui.button("+ 添加供应商").clicked() {
            let mut p = config::OcProvider::default();
            // 新供应商 id 自动取未占用的数字名（同 pi 侧习惯）。
            let mut n = 1;
            while self
                .opencode_models
                .providers
                .iter()
                .any(|q| q.id == n.to_string())
            {
                n += 1;
            }
            p.id = n.to_string();
            p.name = n.to_string();
            self.opencode_models.providers.push(p);
            dirty = true;
        }
        // 写回前先查两处容易踩的坑：id 重复（同键会互相覆盖）、id 为空（写不进去）。
        let ids: Vec<&str> = self
            .opencode_models
            .providers
            .iter()
            .map(|p| p.id.trim())
            .collect();
        let uniq = {
            let mut u = ids.clone();
            u.sort_unstable();
            u.dedup();
            u.len()
        };
        let empty = ids.iter().any(|s| s.is_empty());
        if ids.len() != uniq || empty {
            ui.colored_label(
                egui::Color32::from_rgb(230, 160, 60),
                if empty {
                    "存在空 id 的供应商（不会写入文件）"
                } else {
                    "存在重复的供应商 id（后写的会覆盖前一个）"
                },
            );
        }
        if dirty {
            if let Err(e) = config::save_opencode_providers(&self.opencode_models) {
                self.status = Some(format!("opencode 配置保存失败: {e}"));
            } else {
                self.opencode_default_model = config::opencode_default_model();
            }
        }
    }

    fn input_dialog(&mut self, ui: &mut egui::Ui) {
        let mut dialog = match self.input.take() {
            Some(d) => d,
            None => return,
        };
        let title = dialog.title();
        let is_rename = matches!(dialog, InputDialog::Rename { .. });
        let is_edit_path = matches!(dialog, InputDialog::EditPath { .. });
        let mut commit = false;
        let mut cancel = false;

        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ui.ctx(), |ui| {
                match &mut dialog {
                    InputDialog::AddProject { name, path } => {
                        ui.label(
                            RichText::new("项目名称（留空则使用路径最后一段作为名称）")
                                .weak()
                                .small(),
                        );
                        let name_resp =
                            ui.add(egui::TextEdit::singleline(name).desired_width(340.0));
                        ui.add_space(4.0);
                        ui.label(RichText::new("项目路径").weak().small());
                        ui.horizontal(|ui| {
                            let path_resp = ui.add(
                                egui::TextEdit::singleline(path)
                                    .desired_width(340.0)
                                    .hint_text("选择或输入文件夹路径"),
                            );
                            let browse = ui.button("浏览…").clicked();
                            if browse
                                && let Some(dir) = rfd::FileDialog::new()
                                    .set_title("选择项目文件夹")
                                    .pick_folder()
                            {
                                *path = dir.to_string_lossy().to_string();
                            }
                            if ui.input(|i| i.key_pressed(egui::Key::Enter))
                                && (name_resp.has_focus() || path_resp.has_focus())
                            {
                                commit = true;
                            }
                            if ui.input(|i| i.key_pressed(egui::Key::Escape))
                                && (name_resp.has_focus() || path_resp.has_focus())
                            {
                                cancel = true;
                            }
                        });
                    }
                    InputDialog::Rename { value } | InputDialog::EditPath { value } => {
                        let hint = if is_rename { "新名称" } else { "新路径" };
                        ui.label(RichText::new(hint).weak().small());
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(value)
                                    .desired_width(340.0)
                                    .hint_text(hint),
                            );
                            if !resp.has_focus() {
                                resp.request_focus();
                            }
                            if is_edit_path
                                && ui.button("浏览…").clicked()
                                && let Some(dir) = rfd::FileDialog::new()
                                    .set_title("选择项目文件夹")
                                    .pick_folder()
                            {
                                *value = dir.to_string_lossy().to_string();
                            }
                            if ui.input(|i| i.key_pressed(egui::Key::Enter)) && resp.has_focus() {
                                commit = true;
                            }
                            if ui.input(|i| i.key_pressed(egui::Key::Escape)) && resp.has_focus() {
                                cancel = true;
                            }
                        });
                    }
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("确定").clicked() {
                        commit = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });

        if commit {
            self.commit_input(dialog);
        } else if cancel {
            self.input = None;
        } else {
            self.input = Some(dialog);
        }
    }

    fn confirm_dialog(&mut self, ui: &mut egui::Ui) {
        let dialog = match self.confirm.take() {
            Some(d) => d,
            None => return,
        };
        let confirm_label;
        let message = match &dialog {
            ConfirmDialog::DeleteProject { name, .. } => {
                confirm_label = "确定";
                format!("确定删除项目「{name}」吗？")
            }
            ConfirmDialog::RelaunchSession { title, reason, .. } => {
                confirm_label = "重新打开";
                format!("终端页签「{title}」已崩溃（{reason}），已隔离并关闭。要重新打开它吗？")
            }
            ConfirmDialog::TabOperation { op, title, running, count, .. } => {
                let state = if *running { "运行中" } else { "未运行/已空闲" };
                match op {
                    TabOp::CloseOne => {
                        confirm_label = "仍要关闭";
                        if *running {
                            format!("终端页签「{title}」当前状态：{state}。关闭会终止其中的进程，确定关闭吗？")
                        } else {
                            format!("终端页签「{title}」当前状态：{state}。确定关闭该页签吗？")
                        }
                    }
                    TabOp::CloseMany(scope) => {
                        confirm_label = "仍要关闭";
                        let scope_name = match scope {
                            CloseScope::All => "全部会话页签",
                            CloseScope::Left => "左侧会话页签",
                            CloseScope::Right => "右侧会话页签",
                        };
                        let run_tip = if *running { "，其中有运行中的会话，关闭会终止进程" } else { "" };
                        format!("将关闭{scope_name}（共 {count} 个）{run_tip}。确定继续吗？")
                    }
                    TabOp::Restart => {
                        confirm_label = "仍要重启";
                        if *running {
                            format!("终端页签「{title}」当前状态：{state}。重启会终止当前进程并重新启动，确定继续吗？")
                        } else {
                            format!("终端页签「{title}」当前状态：{state}。确定重新启动该页签吗？")
                        }
                    }
                    TabOp::SwitchCommand(cmd) => {
                        confirm_label = "仍要切换";
                        if *running {
                            format!("终端页签「{title}」当前状态：{state}。切换命令会终止当前进程并以「{cmd}」重启，确定继续吗？")
                        } else {
                            format!("终端页签「{title}」当前状态：{state}。确定切换为「{cmd}」并重启该页签吗？")
                        }
                    }
                }
            }
            ConfirmDialog::CloseApp { running } => {
                confirm_label = "仍要退出";
                format!("当前有 {running} 个终端页签正在运行，退出会终止其中的进程。确定退出吗？")
            }
            ConfirmDialog::RestartApp { running } => {
                confirm_label = "仍要重启";
                format!("当前有 {running} 个终端页签正在运行，重启会终止其中的进程并启动新版本。确定重启吗？")
            }
        };
        let mut yes = false;
        let mut no = false;
        egui::Window::new("确认")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ui.ctx(), |ui| {
                ui.label(message);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(confirm_label).clicked() {
                        yes = true;
                    }
                    if ui.button("取消").clicked() {
                        no = true;
                    }
                });
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    yes = true;
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    no = true;
                }
            });
        if yes {
            match dialog {
                ConfirmDialog::DeleteProject { index, .. } => self.confirm_delete(index),
                ConfirmDialog::RelaunchSession { dir, title, .. } => {
                    self.relaunch_session(dir, title)
                }
                ConfirmDialog::TabOperation { op, index, title, dir, .. } => {
                    self.apply_tab_op(op, index, &title, &dir);
                }
                ConfirmDialog::CloseApp { .. } => {
                    self.close_confirmed = true;
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                ConfirmDialog::RestartApp { .. } => self.do_restart(),
            }
        } else if !no {
            self.confirm = Some(dialog);
        } else if matches!(
            dialog,
            ConfirmDialog::TabOperation { .. } | ConfirmDialog::CloseApp { .. } | ConfirmDialog::RestartApp { .. }
        ) {
            // 弹窗期间屏蔽了终端焦点，取消后得把键盘还给当前终端。
            self.refresh_focus();
        }
    }
}

impl Drop for ClientApp {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl eframe::App for ClientApp {
    /// egui 消费输入之前的钩子：在这里统计滚轮档位。
    ///
    /// 终端滚动必须按「档位」而不是 egui 的 `smooth_scroll_delta` 走：
    /// 后者把一次拨轮摊到 ~50 帧渐进下发（WheelState::after_events），
    /// 按每帧位移换算行数会把一次拨轮放大成几十行（滚一下翻过好几屏）。
    /// 原始事件里档位是干净的：winit 给鼠标滚轮的 Line 单位一格正好 1.0。
    ///
    /// 每帧重置：本字段是「本帧输入」而非队列，没被终端消费的部分直接丢弃
    /// （滚轮不排队——指针在页签栏/设置页上滚就不该留到终端上）。
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.wheel = terminal::collect_wheel(&raw_input.events);
        // 原生标题栏的滚轮 winit 照发，但 egui 看不到指针。记下命中，并把事件
        // 从流里摘掉：切页走 tab_bar 里那条路径，egui 的平滑量也不该漏去别处滚。
        self.title_wheel_hit =
            self.wheel.has_scroll() && cursor_over_titlebar(self.titlebar_hwnd);
        if self.title_wheel_hit {
            raw_input
                .events
                .retain(|e| !matches!(e, egui::Event::MouseWheel { .. }));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // 清理启动时创建的 .running 标记文件。
        if let Ok(exe) = std::env::current_exe()
            && let Some(name) = exe.file_name().and_then(|n| n.to_str())
        {
            let _ = std::fs::remove_file(exe.with_file_name(format!("{name}.running")));
        }
        // 记录打开中的终端页签（退出后下次启动自动重新拉起）。
        // 规则与运行期随时落盘共用 current_tabs_state()，行为保持一致；
        // 同样不允许把非空列表写成空（见 logic() 里 wipe_guard 的说明：
        // 恢复失败后关窗不该把磁盘上待恢复的列表也清掉）。
        let next_tabs = self.current_tabs_state();
        if !next_tabs.dirs.is_empty() || self.config.tabs.dirs.is_empty() {
            self.config.tabs = next_tabs;
        }
        // 注意：关光页签后重启会再恢复一次——宁可多恢复，不可一个都回不来。
        // 窗口状态已在每帧 logic 中记录；运行期已随时落盘，这里退出时保底一次。
        let _ = config::save(&self.config);
    }

    /// 同 ui：逻辑帧的 panic 也隔离（否则穿过 winit 事件循环直接退出进程）。
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let ctx2 = ctx.clone();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.logic_body(ctx, frame))) {
            Ok(()) => self.panic_streak_logic = 0,
            Err(_) => {
                self.panic_streak_logic += 1;
                crate::log_crash("logic-panic", "逻辑帧 panic 已拦截（跳帧继续）");
                if self.panic_streak_logic < 10 {
                    ctx2.request_repaint();
                }
            }
        }
    }

    /// 全局兜底：UI 帧内的 panic 不许把整个软件带崩。
    /// panic 钩子已把现场（文件:line + 回溯）写进 crash.log（见 main.rs）；
    /// 这里只做「记一笔 + 跳过本帧 + 请求重绘」，下一帧继续跑。
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.ui_body(ui, frame))) {
            Ok(()) => self.panic_streak_ui = 0,
            Err(_) => {
                self.panic_streak_ui += 1;
                crate::log_crash("ui-panic", "UI 帧 panic 已拦截（跳帧继续）");
                self.status = Some("界面发生异常，已记录到 crash.log（软件继续运行）".to_string());
                // 连续每帧都崩 = 那段代码死循环：停掉主动重绘，避免日志浸浸。
                if self.panic_streak_ui < 10 {
                    ctx.request_repaint();
                }
            }
        }
    }

}

impl ClientApp {
    fn ui_body(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("tab_bar").show(ui, |ui| self.tab_bar(ui));
        egui::Panel::bottom("status_bar").show(ui, |ui| self.status_bar(ui));

        egui::CentralPanel::default().show(ui, |ui| {
            // 待启动会话在此 spawn：中央面板布局已定，ui.available_size() 即终端真实
            // 面积，按它算行列数启动，TUI 首帧即按最终尺寸画整屏页，无需 resize 纠正。
            // spawn 移到后台线程：ConPTY 初始化 + 子进程创建会阻塞 UI 数百毫秒，
            // 导致首帧卡死、点击/键盘事件全部丢失。
            let pending = std::mem::take(&mut self.pending_launch);
            let pending_rel = std::mem::take(&mut self.pending_relaunch);
            let has_new_spawns = !pending.is_empty() || !pending_rel.is_empty();
            if has_new_spawns {
                let geom = terminal::term_grid_size(ui);
                let (cols, rows) = geom.unwrap_or((80, 24));
                let (tx, rx) = std::sync::mpsc::channel();
                self.spawn_rx = Some(rx);
                let history_lines = self.config.settings.history_lines;
                for p in pending {
                    let title = p.title.clone();
                    let ctx = self.ctx.clone();
                    let wake_ctx = ctx.clone();
                    let tx = tx.clone();
                    self.spawning.push((title, false, None));
                    std::thread::spawn(move || {
                        let result = session::spawn(
                            &p.title, &p.dir, &p.cmd,
                            cols as u16, rows as u16,
                            history_lines,
                            ctx,
                        );
                        let _ = tx.send((result, false, None));
                        // spawn 完成立即唤醒 UI 应用页签（恒定帧率下最多省掉
                        // 一帧 ~100ms 的等待；恢复/重启路径行为一致）。
                        wake_ctx.request_repaint();
                    });
                }
                for p in pending_rel {
                    let title = p.title.clone();
                    let tab_idx = p.tab_index;
                    // spawn 完成后唤醒 UI：占位页签不是前台终端，不唤醒的话新会话
                    // 出现要等到下一帧恒定帧（最多 ~100ms），明显延迟。
                    let ctx = self.ctx.clone();
                    let wake_ctx = ctx.clone();
                    let tx = tx.clone();
                    self.spawning.push((title, false, Some(tab_idx)));
                    std::thread::spawn(move || {
                        let result = session::spawn(
                            &p.title, &p.dir, &p.cmd,
                            cols as u16, rows as u16,
                            history_lines,
                            ctx,
                        );
                        let _ = tx.send((result, false, Some(tab_idx)));
                        wake_ctx.request_repaint();
                    });
                }
                self.screen = Screen::Main;
            }
            // 轮询后台 spawn 结果：先收进临时列表，再逐条处理，避免 &rx 与 &mut self 借用冲突。
            let mut spawn_results: Vec<SpawnResult> = Vec::new();
            if let Some(rx) = &self.spawn_rx {
                while let Ok(item) = rx.try_recv() {
                    self.spawning.pop();
                    spawn_results.push(item);
                }
            }
            for (result, is_restore, saved_index) in spawn_results {
                if is_restore {
                    let themed = self.apply_theme_to(result);
                    if let Some(idx) = saved_index
                        && let Some(slot) = self.restore_slots.get_mut(idx)
                    {
                        *slot = Some(themed);
                    }
                } else if let Some(relaunch_idx) = saved_index {
                    match self.apply_theme_to(result) {
                        Ok(sess) => {
                            // 优先按标题找到对应占位页签（重启期间用户可能拖拽重排
                            // 导致 relaunch_idx 不再指向它），避免幽灵占位页签永驻。
                            let idx = self
                                .tabs
                                .iter()
                                .position(|t| {
                                    matches!(t, Tab::Placeholder { title } if title == &sess.title)
                                })
                                .unwrap_or_else(|| {
                                    relaunch_idx.min(self.tabs.len().saturating_sub(1))
                                });
                            // 如果目标位置是 Placeholder（重启/切换命令），直接替换；
                            // 否则 insert（崩溃恢复等场景）。
                            if matches!(self.tabs.get(idx), Some(Tab::Placeholder { .. })) {
                                self.tabs[idx] = Tab::Session(Box::new(sess));
                            } else {
                                self.tabs.insert(idx, Tab::Session(Box::new(sess)));
                            }
                            self.current = idx;
                            self.term_focused = true;
                            self.screen = Screen::Main;
                            self.refresh_focus();
                            self.status = Some("已启动".to_string());
                        }
                        Err(e) => {
                            // 启动失败：移除 Placeholder，恢复到之前的状态。
                            if matches!(self.tabs.get(relaunch_idx), Some(Tab::Placeholder { .. })) {
                                self.tabs.remove(relaunch_idx);
                                if self.current >= self.tabs.len() {
                                    self.current = self.tabs.len().saturating_sub(1);
                                }
                            }
                            self.status = Some(format!("启动失败: {e}"));
                            self.refresh_focus();
                        }
                    }
                } else {
                    match self.apply_theme_to(result) {
                        Ok(sess) => {
                            self.tabs.push(Tab::Session(Box::new(sess)));
                            self.current = self.tabs.len() - 1;
                            self.term_focused = true;
                            self.screen = Screen::Main;
                            self.status = Some("已启动".to_string());
                        }
                        Err(e) => {
                            self.status = Some(format!("启动失败: {e}"));
                        }
                    }
                }
            }
            // 启动时恢复上次的会话：后台线程 spawn，避免阻塞首帧。
            let pending = std::mem::take(&mut self.pending_restore);
            if !pending.is_empty() {
                let geom = terminal::term_grid_size(ui);
                let (cols, rows) = geom.unwrap_or((80, 24));
                let (tx, rx) = std::sync::mpsc::channel();
                self.spawn_rx = Some(rx);
                self.restore_slots = (0..pending.len()).map(|_| None).collect();
                for (save_i, p) in pending.into_iter().enumerate() {
                    let title = p.title;
                    let dir = p.dir;
                    let cmd = p.cmd;
                    let ctx = self.ctx.clone();
                    let wake_ctx = ctx.clone();
                    let tx = tx.clone();
                    let history_lines = self.config.settings.history_lines;
                    self.spawning.push((title.clone(), true, Some(save_i)));
                    std::thread::spawn(move || {
                        let result = session::spawn(
                            &title, &dir, &cmd,
                            cols as u16, rows as u16,
                            history_lines,
                            ctx,
                        );
                        // saved_index：恢复时按保存时的原序插入，保证页签顺序不因
                        // 后台 spawn 完成先后而打乱。
                        let _ = tx.send((result, true, Some(save_i)));
                        // 恢复完成立即唤醒 UI，页签尽快出现（spawn 慢的页签不拖累
                        // 其他页签应用，全部完成后统一追加）。
                        wake_ctx.request_repaint();
                    });
                }
            }
            // 全部恢复 spawn 完成后（若尚无恢复任务则 skips 返回），按保存序一次性
            // 追加到页签，再应用上次激活页签。避免逐条插入的越界/顺序错乱。
            // 恢复的会话接在首页之后（tabs[0] 恒为首页，设置不再是页签）。
if self.spawning.is_empty() && !self.restore_slots.is_empty() {
                let slots = std::mem::take(&mut self.restore_slots);
                let mut restored = 0usize;
                for slot in slots {
                    match slot {
                        Some(Ok(sess)) => {
                            self.tabs.push(Tab::Session(Box::new(sess)));
                            restored += 1;
                        }
                        Some(Err(e)) => {
                            self.status = Some(format!("启动失败: {e}"));
                        }
                        None => {}
                    }
                }
                if restored > 0 {
                    self.status = Some(format!("已恢复上次的 {restored} 个终端页签"));
                }
            }
            // 应用上次激活页签。与恢复 spawn 解耦：上次停在首页（无会话）时也要
            // 落位，故不挂在上面的 restore_slots 块里。
            if self.spawning.is_empty() {
                if let Some(active) = self.restore_active.take() {
                    self.current = active.min(self.tabs.len() - 1);
                    self.term_focused =
                        matches!(self.tabs.get(self.current), Some(Tab::Session(_)));
                }
            }
            if self.spawning.is_empty() {
                self.spawn_rx = None;
            }

            match self.tabs.get(self.current) {
                Some(Tab::Session(_)) => {
                    // 记录本次终端真实网格尺寸（show_terminal 每帧同步进 grid_size，
                    // 直接读，省去再查一次字体度量）：重开崩溃页签/切换启动命令时按它
                    // spawn，避免 80x24 起步等首帧 resize 的错尺寸启动路径。
                    self.last_term_size = {
                        if let Some(Tab::Session(s)) = self.tabs.get(self.current) {
                            s.grid_size
                        } else {
                            unreachable!()
                        }
                    };
                    // 页签崩溃隔离：渲染闭包可能 panic（egui 绘制/term 越界等）。
                    // catch_unwind 捕获后关闭该页签，整个软件继续运行。
                    let dark = self.effective_dark();
                    let gpu_accel = self.config.settings.gpu_accel;
                    // 设置浮层/页签操作确认打开时终端不得抢焦点/吞键盘：
                    // 前者输入框会打不了字，后者的 Esc/Enter 会被焦点锁吞掉。
                    // 其他确认弹窗（删除项目/崩溃重开）保持原有焦点行为。
                    let overlay_open = self.settings_open
                        || matches!(
                            self.confirm,
                            Some(
                                ConfirmDialog::TabOperation { .. }
                                    | ConfirmDialog::CloseApp { .. }
                                    | ConfirmDialog::RestartApp { .. },
                            )
                        );
                    let mut term_focused_eff = self.term_focused && !overlay_open;
                    let status = &mut self.status;
                    let wheel = &self.wheel;
                    let sess = match self.tabs.get_mut(self.current) {
                        Some(Tab::Session(s)) => s,
                        _ => unreachable!(),
                    };
                    let crashed = match std::panic::catch_unwind(
                        std::panic::AssertUnwindSafe(|| {
                            terminal::show_terminal(
                                ui,
                                sess,
                                dark,
                                status,
                                &mut term_focused_eff,
                                wheel,
                                gpu_accel,
                                &self.config.settings.blocked_keys,
                            );
                        }),
                    ) {
                        Ok(()) => None,
                        Err(payload) => Some(
                            payload
                                .downcast_ref::<&str>()
                                .map(|s| s.to_string())
                                .or_else(|| payload.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "未知错误".to_string()),
                        ),
                    };
                    if !overlay_open {
                        self.term_focused = term_focused_eff;
                    }
                    if let Some(reason) = crashed {
                        let idx = self.current;
                        let (dir, title) = match self.tabs.get(idx) {
                            Some(Tab::Session(s)) => (s.dir.clone(), s.title.clone()),
                            _ => (String::new(), String::new()),
                        };
                        self.close_session(idx);
                        self.confirm = Some(ConfirmDialog::RelaunchSession { dir, title, reason });
                        self.status =
                            Some("该终端页签发生崩溃，已隔离并关闭（其他页签不受影响）。".to_string());
                    }
                }
                Some(Tab::Placeholder { title }) => {
                    // 重启/切换命令期间：显示加载提示，不渲染终端。
                    let title_clone = title.clone();
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() * 0.3);
                            ui.label(RichText::new("🔄 正在重启...").strong().size(20.0));
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!("该页签（{title_clone}）正在后台重新启动，请稍候"))
                                    .weak(),
                            );
                        });
                    });
                }
                _ => {
                    // 设置不再占着一整页（它是右下角浮层），首页照常画在底下：
                    // 开着设置窗口时左栏的项目列表仍然能看、能选。
                    self.home_ui(ui);
                }
            }
        });

        // 浮层两件套放在中央面板**之后**：它们要盖在内容（含终端）之上，且要
        // 用到本帧的窗口坐标，所以放在这里、不放进任何面板。
        self.settings_button(ui);
        self.settings_window(ui);

        self.input_dialog(ui);
        self.confirm_dialog(ui);
    }
    fn logic_body(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 关闭软件：有运行中的页签时先确认，避免误关丢会话。
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_confirmed {
            let running = self.running_tab_count();
            if running > 0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if !matches!(
                    self.confirm,
                    Some(ConfirmDialog::CloseApp { .. } | ConfirmDialog::RestartApp { .. })
                ) {
                    self.confirm = Some(ConfirmDialog::CloseApp { running });
                }
            }
        }

        // 定期静默检查更新：间隔可在设置页调（默认 60 分钟，见
        // `settings.update_check_interval_minutes`）；空闲心跳 500ms 所以准点到。
        // 不弹窗，结果只进状态栏。
        let interval = std::time::Duration::from_secs(
            self.config.settings.update_check_interval_minutes * 60,
        );
        if self.last_update_check.elapsed() >= interval {
            self.check_updates(true);
        }
        // （DwmSetWindowAttribute 触发 DWM 重算非客户区，重置 winit 的 hover 跟踪
        // → 「鼠标悬停激活窗口」失效）。补设走延迟时刻：egui 深浅切换会在帧尾经
        // ViewportCommand::SetTheme 让 winit SetWindowTheme("") 复位标题栏为浅色，
        // 立即补设压不住，延迟一拍再钉回黑。
        // 跟随系统：系统深浅变化时重应用主题并广播到所有会话。
        let cur_dark = self.effective_dark();
        if cur_dark != self.last_theme_dark {
            self.last_theme_dark = cur_dark;
            apply_theme(ctx, cur_dark);
            self.broadcast_theme();
            self.theme_settle_at =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
            ctx.request_repaint();
            set_dwm_dark(self.titlebar_hwnd);
            self.titlebar_restore_at =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(200));
        }
        // 延迟补设黑色标题栏：等 winit 应用完帧尾的 SetTheme 命令后再压一次。
        if let Some(t) = self.titlebar_restore_at
            && std::time::Instant::now() >= t
        {
            self.titlebar_restore_at = None;
            set_dwm_dark(self.titlebar_hwnd);
        }

        // ── Ctrl+(Shift+)Tab 循环切换页签 ──
        // 在 logic() 用 consume_key 消费：事件从流里移除，ui() 里终端输入循环
        // 收不到 → 不会当作 \t/\x1b[Z 转发给子进程。egui matches_logically 忽略
        // 多余的 Shift/Alt，必须先判 Ctrl+Shift+Tab（后退）再判 Ctrl+Tab
        // （前进），否则 Ctrl+Shift+Tab 会被前进分支吞掉（见 egui 0.36
        // input_state::consume_key 文档）。
        let (tab_back, tab_fwd) = ctx.input_mut(|i| {
            let back = i.consume_key(
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::Tab,
            );
            let fwd = !back && i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab);
            (back, fwd)
        });
        if tab_back || tab_fwd {
            if let Some(target) = tab_cycle_target(&self.tabs, self.current, tab_fwd) {
                self.current = target;
                self.refresh_focus();
// 切入口即视为已查看（清 ✅ 与 `任务完成` 通知，与点击页签一致；
                // 前台每帧同步与 update_done_states 随本帧随后生效）。
                if let Some(Tab::Session(s)) = self.tabs.get(self.current) {
                    s.has_been_viewed.store(true, Ordering::Relaxed);
                }
            }
        }

        // 窗口回到前台 = 「人在看当前页签」→ 抹 ✅（与如何拉回无关：点击/悬停
        // 激活/Alt-Tab/键盘切回一视同仁；纯函数见 window_activated_events）。
        if window_activated(ctx)
            && let Some(Tab::Session(s)) = self.tabs.get(self.current)
        {
            s.has_been_viewed.store(true, Ordering::Relaxed);
        }

        // 「已查看」同时管 ✅ 图标与**系统通知**：切到别的页签、或鼠标把窗口点回
        // 前台就把 ✅ 清成空（tab_icon_from_snap 每帧直读，立刻生效）。记账点三处：
        // 这两处 + 终端内单击/滚轮（terminal.rs show_terminal，人在那页上动过就是
        // 看过了）。打字**不算**——回显与真输出同路，状态只该看输出。
        // 没交互过就一直算「未查看」→ 激活页签跑完照样亮 ✅；新一轮输出会复位
        // viewed（session.rs 读循环），下一轮跑完再亮。
        for (i, t) in self.tabs.iter().enumerate() {
            if let Tab::Session(s) = t {
                // foreground 只管「是不是当前页签」（update_exited 用它决定退出
                // 判定的频率），**不**跟着 app_fg 走：改它会让失焦时退出回收退到
                // 低频轮询，与本需求无关。
                let fg = i == self.current;
                // 只同步「是不是当前页签」这一个事实（reader 据此决定要不要唤醒
                // UI / 重建整屏格子，update_exited 据此选收割频率）。切回前台**不**
                // 动任何时间戳：后台期间 reader 照跑、时间戳照刷，攒下的那份就是
                // 真相；再人为清零只会让刚看过的那一屏白挂一个门槛期的 🔄。
                s.foreground.store(fg, Ordering::Relaxed);
            }
        }

        // ✅ 稳定计时 / 「执行完成」通知状态机（原在 tab_bar 渲染路径）：
        // 与退出判定同在 logic() 跑，UI 只读图标。
        self.update_done_states(ctx);

        // 主题切换后的延迟全量重绘：到点后把所有会话缓存再清一遍并强制整帧。
        if let Some(t) = self.theme_settle_at {
            if std::time::Instant::now() >= t {
                self.theme_settle_at = None;
                for tab in &mut self.tabs {
if let Tab::Session(s) = tab {
                        s.caret_scan = None;
                        s.cached_ansi_rgb = None;
                    }
                }
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(
                    t.saturating_duration_since(std::time::Instant::now()),
                );
            }
        }

        // ── 帧率调度（cmd/conhost 式：有脏区才持续刷新，静止降为慢心跳）──
        // 有活干（输出在途/加载/交互/下载/后台 spawn）→ 按配置帧率；
        // 全部静止 → IDLE_HEARTBEAT_MS 慢心跳兜底，省 ~95% 空闲重绘。
        // 输出唤醒不再由 reader 线程直接 request_repaint（持续输出会把整窗
        // 帧率顶到 CPU 全速，干扰 winit hover 跟踪 → 悬停激活失效）：
        // SessionListener 只发合并信号（容量 1），此处消费后按配置帧率唤醒。
        // 后台页签不消费信号（画面不可见，切回那帧自然重绘）。
let mut busy = self.downloading
            || !self.spawning.is_empty()
            || self.theme_settle_at.is_some()
            || ctx.input(|i| i.pointer.any_down());
// 交互活跃：最近有键盘/IME/粘贴输入，或 500ms 内有滚轮。优先级高于
        // busy（输出在途时也先保证回显跟手）。
let now_ms = crate::now_ms();
        // 打字与滚轮不分开档：一有活动就按全局最快帧（INTERACT_FRAME_MS）。
        let mut interacting = self.tabs.get(self.current).is_some_and(|t| {
            let Tab::Session(s) = t else { return false };
            let li = s.last_input_ms.load(Ordering::Relaxed);
            let ls = s.last_scroll_ms.load(Ordering::Relaxed);
            (li != 0 && now_ms.saturating_sub(li) < INPUT_ACTIVE_MS)
                || (ls != 0 && now_ms.saturating_sub(ls) < SCROLL_ECHO_MS)
        });
// Ctrl/⌘ 按住期间强制最快档（30 FPS）：终端里靠**物理 V 键状态**认 Ctrl+V 手势
        // （文件剪贴板时 egui 一个事件都不给，见 terminal.rs v_key_down），
        // 全靠帧采样。IDLE 500ms 心跳会跳过 ~100ms 的一次轻点，Ctrl+V 偶发
        // 粘不上；按住 Ctrl 本来就是「人正在按键」，也算交互。
        let ctrl_held = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
        if ctrl_held && matches!(self.tabs.get(self.current), Some(Tab::Session(_))) {
            interacting = true;
        }
        if let Some(Tab::Session(s)) = self.tabs.get(self.current) {
            // 仅前台页签消费合并信号：解析线程有新输出待画时按配置帧率刷新。
            if s.redraw_rx.try_recv().is_ok() {
                busy = true;
            }
            if !busy {
                let now_ms = crate::now_ms();
                // 仅前台页签的近期输出/加载态拉高整窗帧率；后台页签输出只更新
                // 图标（IDLE_HEARTBEAT_MS=500ms 心跳轮询），不再连带全窗刷新
                // （连带刷=悬停激活干扰源）。
                if now_ms.saturating_sub(s.last_output_ms.load(Ordering::Relaxed)) < 300
                    || s.loading_active(now_ms)
                {
                    busy = true;
                }
            }
        }
let app_fg = crate::app_is_foreground(self.titlebar_hwnd, ctx.input(|i| i.focused));
        let delay_ms = frame_delay_ms(interacting, busy, app_fg);
        ctx.request_repaint_after(std::time::Duration::from_millis(delay_ms));
        self.bg_frame = self.bg_frame.wrapping_add(1);

        // 更新检查结果回到状态栏（下载进度不走这里：那只在设置页按钮后面刷）。
        if let Ok((msg, latest)) = self.update_rx.try_recv() {
            // 已下载待重启：忽略迟到的“发现新版本”检查结果，避免重复提示下载。
            if self.update_done && latest.is_some() {
                // no-op
            } else {
                self.dl_progress = None; // 任何一条终态/中间态消息都让上一条进度过期
                // 完成消息只在下载线程成功替换 exe 后发出：置标记，状态栏改显
                // 「重启应用」按钮。失败消息（“下载失败…重试”）不含该前缀。
                if msg.contains("下载完成") {
                    self.update_done = true;
                }
                // 取消/失败时立即重置 downloading 状态，UI 即时恢复。
                // **中间态的「第 n/5 次…自动重试」不能复位**：复位会让「✕ 取消」
                // 按钮消失，下载线程却还在后台重试 → 用户按不到停止（无限循环体感）。
                if msg.contains("已取消") || msg.contains("已停止重试") || msg.contains("已停止自动重试") {
                    self.downloading = false;
                    self.download_progress_rx = None;
                }
                self.status = Some(msg);
                self.update_latest = latest;
                // 自动下载：发现新版本即开工，无需手动点「⬇ 下载」。
                // 下载中 / 已装好待重启时不动，避免重启提示被覆盖或重复下载。
                self.auto_start_pending_updates();
                ctx.request_repaint();
            }
        }
        // 下载进度只存文本，画在设置页更新区（状态栏不再被每秒十余次的百分比刷屏）。
        if let Some(rx) = &self.download_progress_rx
            && let Ok((downloaded, total)) = rx.try_recv()
        {
            self.dl_progress = Some(Self::progress_text(downloaded, total));
            ctx.request_repaint();
        }
        // 下载线程结束后清理通道：仅当发送端已全部掉落（线程退出）才清理，
        // 重试等待期（3 秒休眠无进度消息）不误判为结束。
        if self.downloading
            && self
                .download_progress_rx
                .as_ref()
                .is_some_and(|rx| matches!(rx.try_recv(), Err(TryRecvError::Disconnected)))
        {
            self.downloading = false;
            self.download_progress_rx = None;
            self.dl_progress = None;
            ctx.request_repaint();
        }
        // pi / opencode 的检查/下载事件：排空通道逐条消费（一次 try_recv
        // 只取一条，检查+下载进度混在一个通道里，逐帧多条才不会漏）。
        while let Ok((idx, ev)) = self.tool_rx.try_recv() {
            if idx >= self.tools.len() {
                continue;
            }
            match ev {
                ToolEvent::Checked { local, latest, install_dir, missing } => {
                    let auto_install = self.config.settings.auto_download_update;
                    // 本地版本认不出时以「我们刚装上的 tag」兜底。
                    let local = local_version_with_floor(
                        &local,
                        self.tools[idx].installed_tag.as_deref(),
                    );
                    self.tools[idx].local = local.clone();
                    self.tools[idx].install_dir = install_dir;
                    self.tools[idx].missing = missing;
                    // 检查结果以本次为准：正在下载/重试中不抢按钮（点了会
                    // 重复起一个线程），只更新版本号与安装目录。
                    if self.tools[idx].downloading {
                        continue;
                    }
                    if missing {
                        // 未检测到：不抢已有状态栏文案（检查是静默触发的，不扰民），
                        // 但工具状态要收干净——由 missing 标记在状态栏持续给出
                        // 「⬇ 安装」按钮（版本号在点下去时现查）。
                        self.tools[idx].latest = None;
                        self.tools[idx].downloading = false;
                        let dir = self.tools[idx].install_dir.to_string_lossy().into_owned();
                        log_update(&format!(
                            "检查更新 {} 未安装，下载入口装到 {dir}",
                            TOOL_SPECS[idx].label
                        ));
                        if self.status.as_deref().is_none_or(|s| s.is_empty()) {
                            // 点下去才发现按钮不在（多条时收进了「⬇ 工具 N」菜单）。
                            self.status = Some(if dir.is_empty() {
                                format!("未检测到 {}，请手动安装", TOOL_SPECS[idx].label)
                            } else {
                                format!(
                                    "未检测到 {label}，点右侧按钮装到本软件目录",
                                    label = TOOL_SPECS[idx].label
                                )
                            });
                        }
                    } else {
                        self.tools[idx].latest = latest.clone();
                        // 找到新版本才占用状态栏（已是最新时保持现状，不扰民）。
                        if let Some(tag) = latest {
                            self.status = Some(format!(
                                "发现 {} 新版本 {tag}（当前 {}），{}",
                                TOOL_SPECS[idx].label,
                                if local.is_empty() { "未知".to_string() } else { local },
                                if auto_install { "正在自动下载…" } else { "点击状态栏按钮下载" }
                            ));
                        }
                    }
                    // 自动下载：pi / opencode 发现新版本或本机未安装时立刻开工，
                    // 与「自动下载更新」开关对本软件的行为保持一致。
                    if auto_install {
                        self.auto_start_tool_download(idx);
                    }
                }
                ToolEvent::Status(msg) => {
                    // 进程重启到新链/重试等待期：上一条字节进度已失效，收掉。
                    self.tools[idx].progress = None;
                    self.status = Some(msg);
                }
                ToolEvent::Progress(downloaded, total) => {
                    self.tools[idx].progress = Some(Self::progress_text(downloaded, total));
                }
                ToolEvent::Done { msg, version } => {
                    // 首次安装（was_missing）顺手把新 exe 写进「启动命令」列表：
                    // 用户点完「⬇ 安装」就该能直接用它启动页签，不必再去设置页手加。
                    let was_missing = self.tools[idx].missing;
                    // 版本号直接采信刚装上的 tag（见 run_tool_update 的说明）。
                    self.tools[idx].local = version.clone();
                    self.tools[idx].installed_tag = Some(version);
                    self.tools[idx].latest = None;
                    self.tools[idx].pending_tag = None;
                    self.tools[idx].progress = None;
                    // 装完 exe 已在安装目录里，不再是「未安装」：状态栏那个
                    // 「⬇ 安装」按钮自行退场。
                    self.tools[idx].missing = false;
                    let mut msg = msg;
                    if was_missing {
                        let exe = self.tools[idx]
                            .install_dir
                            .join(TOOL_SPECS[idx].exe_name)
                            .to_string_lossy()
                            .into_owned();
                        match self.auto_configure_installed_tool(&exe) {
                            Ok(how) => msg = format!("{msg}，{how}"),
                            Err(e) => msg = format!("{msg}，但写入启动命令失败: {e}"),
                        }
                    }
                    self.status = Some(msg);
                    // 另一个工具（如 pi）的状态重新对一下盘：装完 opencode 后它
                    // 到底还是“未安装”还是已经被人装好了，磁盘说了算。
                    self.refresh_tool_presence();
                }
                ToolEvent::Finished => {
                    self.tools[idx].downloading = false;
                    self.tools[idx].progress = None;
                    // 非成功结束（取消/被占用/重试到顶）：把下载按钮重新点亮，
                    // 用户可直接再点一次重试。Done 已在上面清了 pending_tag，
                    // 所以不会在这里把刚装好的版本又标成“有新版本”。未安装
                    // （missing）时按钮本就常在，pending_tag 为空也不影响。
                    if self.tools[idx].pending_tag.is_some() {
                        self.tools[idx].latest = self.tools[idx].pending_tag.clone();
                    }
                    self.tools[idx].pending_tag = None;
                }
            }
            ctx.request_repaint();
        }
        let exited = self.update_exited(ctx);
        if exited {
            self.status = Some("有会话已退出".to_string());
            ctx.request_repaint();
        }

        // 记录窗口状态（每帧刷新内存态，运行期随时落盘，退出时再保底一次）。
        // 只读需要的三个字段，不整份 clone ViewportInfo（内含多个 String 字段，每帧一次）。
        let prev_window = self.config.window.clone();
        ctx.input(|i| {
            let vp = i.viewport();
            self.config.window.maximized = vp.maximized.unwrap_or(false);
            if !self.config.window.maximized {
                if let Some(r) = vp.outer_rect {
                    self.config.window.pos = Some([r.min.x, r.min.y]);
                }
                if let Some(r) = vp.inner_rect {
                    self.config.window.size = Some([r.width(), r.height()]);
                }
            }
        });
        let window_changed = prev_window != self.config.window;

        // 配置随时落盘（防闪退丢配置）：
        // - 页签结构变化（打开/关闭/切换/拖拽/会话退出）→ 立即保存；
        // - 仅窗口位置/尺寸变化（拖动/缩放每帧连续变）→ 节流到
        //   CONFIG_SAVE_INTERVAL 写一次，避免拖动窗口时写盘风暴。
        // 恢复/启动中的会话还没长成真实页签前不落盘：此时 current_tabs_state()
        // 会算出空列表，提前写盘会把磁盘上待恢复的页签列表清空。
        let tabs_state = self.current_tabs_state();
        let tabs_changed = tabs_state != self.config.tabs;
        // 自动落盘绝不把「有页签」写成「没页签」：恢复失败、会话全退、或还在启动
        // 中时 current_tabs_state() 会算出空列表，写进磁盘等于把下次要恢复的列表
        // 清掉（死机/断电后开机一个页签都回不来的直接原因）。真关光了页签时由
        // on_exit 写空（正常关窗）；结束进程那种非正常退出宁可下次多恢复几个。
        let wipe_guard = tabs_state.dirs.is_empty() && !self.config.tabs.dirs.is_empty();
        let settled = self.pending_launch.is_empty()
            && self.pending_restore.is_empty()
            && self.pending_relaunch.is_empty()
            && self.spawning.is_empty();
        let window_debounce_ok = self.last_config_save.elapsed() >= CONFIG_SAVE_INTERVAL;
        if settled && ((tabs_changed && !wipe_guard) || (window_changed && window_debounce_ok)) {
            self.config.tabs = tabs_state;
            self.persist_config();
        }

        // 窗口标题保持固定，不根据等待输入状态动态修改。
        // 动态标题会频繁调用 send_viewport_cmd，可能干扰 winit 的 hover 跟踪，
        // 导致 Windows「鼠标悬停激活窗口」失效。等待输入的状态由页签空图标表达。
    }

    // ── 设置：右下角按钮 + 可关可拖的浮层窗口 ──────────────────────────────
    //
    // 旧版把设置做成页签栏里常驻的「⚙ 设置」页签（首页右边、不可关不可拖）。
    // 现方案：一颗固定在右下角的「⚙ 设置」按钮，点开一个浮层窗口。窗口
    // ① 不默认打开（启动时收起）② 有 ×（整条标题栏 = 拖动把手）
    // ③ 拖过就记住位置（config.settings.settings_win_pos），没拖过就贴右下角。
    //
    // 为什么用 Area 而不是 egui::Window：Window 自带标题栏/折叠箭头/阴影一整套，
    // 尺寸还会被内容撑开（本页全是表格与滑杆，宽度一抖整页就跳）；Area + 自己画的
    // 标题栏只有「拖动 + × + 一块矩形」，行为完全可控。

    /// 右下角的「⚙ 设置」按钮（常驻，永远在内容之上）。
    ///
    /// 位置贴死内容区右下角，上下左右都不留白：ui() 里的 ui.max_rect() 已经是
    /// 「除去顶部页签栏与底部状态栏」的内容区，直接量它即可，不用硬编码状态栏
    /// 高度（改状态栏高度时按钮跟着走）。
    ///
    /// 注意它和设置窗口**共用右下角**：窗口默认位置正是「右下角减去窗口尺寸」，
    /// 于是窗口一打开就正好盖住这颗按钮——这是故意的：窗口开着时按钮的用途变成
    /// 「收起来」，被盖住就不该抢点击。收起后按钮露出来，位置本身没变（不会
    /// 在界面上跳来跳去）。
    /// 打开时只置 `settings_just_opened`：设置窗口靠它跳过本帧的「点窗外收起」，
    /// 否则刚被打开就被同一次点击关掉（按钮/状态栏提示都在窗口矩形之外）。
    fn settings_button(&mut self, ui: &mut egui::Ui) {
        let bounds = ui.max_rect();
        let pos = bounds.right_bottom();
        egui::Area::new(egui::Id::new("settings_btn"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            // 以右下角为锚：按钮尺寸随字体/DPI 变化时右下角不动，不会顶出窗口。
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .interactable(true)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                let resp = ui.add(
                    egui::Button::new(RichText::new("⚙ 设置").strong())
                        .min_size(egui::vec2(72.0, 26.0))
                        .corner_radius(6.0),
                );
                let resp = resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("打开/收起设置（拖标题栏可移动，点 × 关闭）");
                if resp.clicked_by(egui::PointerButton::Primary) {
                    // 一个按钮两种用途：关着就开、开着就收（开着时它是「回到内容」
                    // 的入口——浮层压住右下角时，用户第一反应也是再点一下它）。
                    if self.settings_open {
                        self.close_settings();
                    } else {
                        self.open_settings();
                    }
                }
            });
    }

    /// 设置浮层窗口本体（关闭状态下**什么都不画**：不占位、不吃点击）。
    ///
    /// 点窗口外任意处 = 收起（浮层遮挡时「先点一下外面」是用户的自然动作，
    /// 不必去找 × 或那颗被盖住的 ⚙）。`just_opened` 表示本帧刚由按钮或状态栏
    /// 更新提示打开：那一帧的点击就是「打开」本身，不能再当「点外面」。
    fn settings_window(&mut self, ui: &mut egui::Ui) {
        let just_opened = std::mem::take(&mut self.settings_just_opened);
        if !self.settings_open {
            return;
        }
        let bounds = ui.max_rect();
        // 本帧起点：没拖过 = 贴右下角（跟随窗口缩放），拖过 = 存下的位置（但夹回
        // 窗口内）。位置只在这里算一次，标题栏拖动改的是 self.settings_win_pos。
        let mut pos = self.settings_win_pos_of(bounds);
        // 尺寸：定宽，高度取「内容区高度 - 留白 - 按钮带」，再夹进 [240, 规格高]：
        // 小窗口下不能把设置页挤成一条缝（内部是 ScrollArea，放不下就滚）。
        //
        // 宽度还有个下限 320：设置页里的滑杆/表格/输入框都是按几百像素排的，
        // 再窄就只剩「控件互相挤」，不如让窗口探出可视区（有 constrain 夹回来）
        // ——实际能不能窄到这个数由窗口最小宽度（760）兜住，这行只防极端 DPI。
        let h = (bounds.height() - SETTINGS_WIN_MARGIN * 2.0 - 30.0).clamp(240.0, SETTINGS_WIN.h);
        let w = SETTINGS_WIN.w.min(bounds.width() - 24.0).max(320.0);
        let mut closed = false;
        let area = egui::Area::new(egui::Id::new("settings_win"))
            .order(egui::Order::Foreground)
            .current_pos(pos)
            .interactable(true)
            .constrain(true);
        let out = area.show(ui.ctx(), |ui| {
            ui.set_width(w);
            ui.set_height(h);
            egui::Frame::new()
                .fill(ui.visuals().window_fill)
                .stroke(ui.visuals().window_stroke)
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    // ── 标题栏：整条都是拖动把手，右端一颗 × ──
                    // 两个互不重叠的交互区：先注册 ×（右端 24px），再注册拖动区
                    // （左端到 × 左边）。指针在 × 上时拖动区拿不到 hover，也就
                    // 不会一边想关一边把窗口拖走。
                    let bar_h = 24.0;
                    let (bar_rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), bar_h),
                        egui::Sense::hover(),
                    );
                    let close_r = egui::Rect::from_min_max(
                        egui::pos2(bar_rect.right() - 24.0, bar_rect.top()),
                        bar_rect.right_bottom(),
                    );
                    let close_resp = ui.interact(
                        close_r,
                        egui::Id::new("settings_win_close"),
                        egui::Sense::click(),
                    );
                    if close_resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        ui.painter().rect_filled(
                            close_r.expand(-4.0),
                            4.0,
                            ui.visuals().widgets.hovered.bg_fill,
                        );
                    }
                    if close_resp.clicked_by(egui::PointerButton::Primary) {
                        closed = true;
                    }
                    ui.painter().text(
                        close_r.center(),
                        egui::Align2::CENTER_CENTER,
                        CLOSE_GLYPH,
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().strong_text_color(),
                    );
                    let drag_rect = egui::Rect::from_min_max(
                        bar_rect.min,
                        egui::pos2(close_r.left(), bar_rect.bottom()),
                    );
                    let drag_resp = ui.interact(
                        drag_rect,
                        egui::Id::new("settings_win_drag"),
                        egui::Sense::click_and_drag(),
                    );
                    if drag_resp.hovered() || drag_resp.dragged() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                    if drag_resp.dragged() {
                        // 拖动：把起点改成「本帧起点 + 本次鼠标位移」，并立刻钉成固定
                        // 值——从这一刻起它不再跟窗口缩放漂，符合用户预期。
                        pos += drag_resp.drag_delta();
                        self.settings_win_pos = pos;
                        self.config.settings.settings_win_pos = Some([pos.x, pos.y]);
                    }
                    ui.painter().text(
                        drag_rect.left_center() + egui::vec2(2.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        "⚙ 设置",
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().strong_text_color(),
                    );
                    ui.add_space(4.0);
                    // ── 设置页正文 ──
                    // 很长（启动命令列表 / 工具更新路径 / 供应商配置三个页签 /
                    // 深浅主题…），固定高度里放不下就自己滚：auto_shrink([false,false])
                    // = 宽高都撑满，内容短时也不会缩成一条、右侧不留白。
                    egui::ScrollArea::vertical()
                        .id_salt("settings_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.settings_ui(ui));
                });
        });
        // Area 会把位置夹进窗口并取整：记下这一帧的真实落点，下次从这里出发。
        self.settings_win_pos = out.response.rect.min;
        // 拖出可见区之后兜底：窗口缩小/换显示器把位置夹回来后**落盘**一次，
        // 否则下次仍是那个够不着的老坐标。只在真被夹动时写，别每帧写盘。
        if let Some([x, y]) = self.config.settings.settings_win_pos
            && ((x - pos.x).abs() > 0.5 || (y - pos.y).abs() > 0.5)
        {
            self.config.settings.settings_win_pos = Some([pos.x, pos.y]);
        }
        // 点窗外收起：egui 的 click 已排除拖动（拖标题栏/拖选文本不会误关）。
        let clicked_outside = !just_opened
            && ui.input(|i| {
                i.pointer.any_click()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !out.response.rect.contains(p))
            });
        if closed || clicked_outside || out.response.should_close() {
            self.close_settings();
        }
    }
}
#[cfg(test)]
mod cap_k_tests {
    use super::ClientApp as App;

    #[test]
    fn display_in_k_without_losing_precision() {
        assert_eq!(App::fmt_cap_k(200_000), "200k");
        assert_eq!(App::fmt_cap_k(16_384), "16.384k");
        assert_eq!(App::fmt_cap_k(102_400), "102.4k");
        assert_eq!(App::fmt_cap_k(1_024_000), "1024k");
    }

    #[test]
    fn round_trip_keeps_stored_value() {
        for v in [0u64, 999, 16_384, 128_000, 1_024_000] {
            let shown = App::fmt_cap_k(v);
            assert_eq!(App::parse_cap_k(&shown), Some(v), "{shown}");
        }
        assert_eq!(App::parse_cap_k(" 200K "), Some(200_000));
        assert_eq!(App::parse_cap_k("128000"), Some(128_000));
        assert_eq!(App::parse_cap_k("abc"), None);
        assert_eq!(App::parse_cap_k("-1k"), None);
    }
}

#[cfg(test)]
mod tab_icon_tests {
    use super::{
        icon_code, icon_code_with_prog, icon_from_code, state_due, tab_icon, toast_quiet_enough,
        DONE_QUIET_MS, ICON_BLOCKED, ICON_BUSY, ICON_DONE, ICON_EMPTY, ICON_ERR, ICON_WARN,
        SNAP_EXITED, STATE_CHECK_MS, TOAST_QUIET_MS,
    };

    /// 只喂「屏幕最后一次变化距今多久」+「是否已查看」。
    fn icon(count: u32, viewed: bool, silent_ms: u64) -> Option<&'static str> {
        let now = 100_000u64;
        tab_icon(false, false, count, viewed, now - silent_ms, now, DONE_QUIET_MS)
    }

    // 屏幕刚变过 → 🔄（count=0 也算：用户刚敲完命令输出一行提示符）。
    #[test]
    fn any_recent_change_shows_running() {
        assert_eq!(icon(10, false, 2_000), Some("🔄"));
        assert_eq!(icon(0, false, 2_000), Some("🔄"));
    }

    /// 主回归（用户反馈「git pull 页签已亮 ✅，进度却还在刷」）：进度条每跳只改
    /// 1~3 格、间隔可达 1s，**必须**算「还在跑」。只要判据回到「≥4 格的成规模
    /// 内容」这条就红。
    #[test]
    fn slow_progress_bar_never_shows_done() {
        for gap in [250u64, 500, 800, 999, DONE_QUIET_MS - 1] {
            assert_eq!(
                icon(10, false, gap),
                Some("🔄"),
                "屏幕上 {gap}ms 前还变过格，不许报完成"
            );
        }
        // 已过门槛 → 落回 ✅ / 已查看则空。
        assert_eq!(icon(10, false, DONE_QUIET_MS), Some("✅"));
        assert_eq!(icon(10, true, DONE_QUIET_MS), None);
    }

    // 静默满 DONE_QUIET_MS 才判完成；差 1ms 都不行。
    #[test]
    fn done_needs_the_full_quiet_window() {
        assert_eq!(icon(10, false, DONE_QUIET_MS - 1), Some("🔄"));
        assert_eq!(icon(10, false, DONE_QUIET_MS), Some("✅"));
        // 已查看的页签过门槛后落空。
        assert_eq!(icon(10, true, DONE_QUIET_MS - 1), Some("🔄"));
        assert_eq!(icon(10, true, DONE_QUIET_MS), None);
    }

    // 已退出 / 启动加载具有最高优先级。
    #[test]
    fn exited_and_loading_override() {
        let now = 100_000u64;
assert_eq!(tab_icon(true, false, 10, false, now, now, DONE_QUIET_MS), Some("❌"));
assert_eq!(tab_icon(false, true, 10, false, now, now, DONE_QUIET_MS), Some("🔄"));
        // 静止 10s 也已退出 → ❌ 压过 ✅。
assert_eq!(tab_icon(true, false, 10, false, now - 10_000, now, DONE_QUIET_MS), Some("❌"));
    }

    // 零变化会话（时间戳恒 0）不假闪 🔄、也不亮 ✅：没内容可看。
    #[test]
    fn never_changed_session_shows_nothing() {
assert_eq!(tab_icon(false, false, 0, false, 0, 100_000, DONE_QUIET_MS), None);
assert_eq!(tab_icon(false, false, 10, false, 0, 100_000, DONE_QUIET_MS), None);
    }

    // 整屏重画同样的字 = diff 0 → reader 不刷时间戳 → 过门槛就是 ✅。
    #[test]
    fn identical_repaint_is_not_progress() {
        assert_eq!(icon(10, false, 10_000), Some("✅"));
    }

    // 滚动/翻页只改视口、reader 侧已按 display_offset 跳过，不刷任何时间戳。
    #[test]
    fn scrolling_does_not_count_as_update() {
        assert_eq!(icon(10, false, 10_000), Some("✅"));
    }

    // 1s 门限：默认最快一秒重算一次，三条事件通道立即放行。
    #[test]
    fn state_snapshot_rechecks_at_most_once_a_second() {
        let now = 100_000u64;
        let idle = ICON_EMPTY;
        assert!(state_due(0, now, 0, idle, false, false));
        assert!(!state_due(now - 200, now, now - 10_000, idle, false, false));
        assert!(!state_due(now - STATE_CHECK_MS + 1, now, now - 10_000, idle, false, false));
        assert!(state_due(now - STATE_CHECK_MS, now, now - 10_000, idle, false, false));
        // 屏幕刚变过 → 立刻重算。
        assert!(state_due(now - 200, now, now - 100, idle, false, false));
        // 退出/加载态翻转 → 立刻重算。
        assert!(state_due(now - 200, now, now - 10_000, idle, true, false));
        assert!(state_due(now - 200, now, now - 10_000, idle, false, true));
        // 快照位已与实际一致 → 不必重算。
        let snap_exit = idle | SNAP_EXITED;
        assert!(!state_due(now - 200, now, now - 10_000, snap_exit, true, false));
    }

    /// 通知侧静默门槛必须**严于**页签图标（用户反馈「老是错误弹任务完成」）。
    #[test]
    fn toast_needs_more_silence_than_the_icon() {
        let now = 100_000u64;
        assert!(!toast_quiet_enough(now - TOAST_QUIET_MS, now));
        assert!(toast_quiet_enough(now - TOAST_QUIET_MS - 1, now));
        assert!(
            TOAST_QUIET_MS > DONE_QUIET_MS,
            "通知门槛要宽于页签图标的静默门槛（实测 {TOAST_QUIET_MS} / {DONE_QUIET_MS}）"
        );
    }

    /// 从未有内容（时间戳仍是初始 0）不得走完成通知：0 距 now 恒「远超门槛」。
    #[test]
    fn never_output_session_never_toasts() {
        assert!(!toast_quiet_enough(0, 100_000));
    }

    /// 渲染路径的**实时纠正**（用户反馈「页签状态跟实际不一致」）：图标码是
    /// STATE_CHECK_MS=1s 才重算一份的采样，采样之后屏幕又变过/又停够门槛的那
    /// 半拍，快照是陈的。`live_icon_code` 按此刻的时间戳重跑同一套判据。
    /// 这是纯函数层面对照：直接按 icon_code(tab_icon(..)) 语义钉住。
    #[test]
    fn live_code_follows_the_screen_not_the_snapshot() {
        let now = 100_000u64;
        let code = |silent_ms: u64, viewed: bool| {
            icon_code(tab_icon(
                false,
                false,
                10,
                viewed,
                now - silent_ms,
                now,
                DONE_QUIET_MS,
            ))
        };
        // 采样之后刚变过（静默 100ms）→ 🔄，哪怕快照那一份还写着空/✅。
        assert_eq!(code(100, false), ICON_BUSY);
        // 采样之后停够门槛 → ✅（未查看）/ 空（已查看）。
        assert_eq!(code(DONE_QUIET_MS, false), ICON_DONE);
        assert_eq!(code(DONE_QUIET_MS, true), ICON_EMPTY);
        // 门槛差 1ms 都不放行：🚦 与 ✅ 的边界必须与快照那份完全一致
        // （同判据同输入，两个消费者不许各判各的）。
        assert_eq!(code(DONE_QUIET_MS - 1, false), ICON_BUSY);
    }

    /// 采样快照回归（用户反馈「后台页签明明在跑，状态却经常变空」）：图标读的是
    /// STATE_CHECK_MS=1s 才重算一份的**采样**结果。画面每 `tick` 变一次时，任一
    /// 采样时刻距上次变化的年龄 ≤ tick，所以只要 tick < DONE_QUIET_MS 就必须恒 🔄。
    /// tick=1000ms 曾按「秒表不算内容」被判成 ✅ —— 现在按忠实显示优先，同样 🔄。
    #[test]
    fn sampled_snapshot_keeps_a_changing_tab_busy_at_any_tick() {
        for tick in [100u64, 250, 500, 800, 1_000, 2_000] {
            let now = 100_000u64;
            // 最坏相位：变化刚发生在两个采样点正中间。
            let age = tick / 2;
            assert_eq!(
                tab_icon(false, false, 1, true, now - age, now, DONE_QUIET_MS),
                Some("🔄"),
                "tick={tick}ms：画面在变就必须恒 🔄，不许掉成空"
            );
        }
    }

    /// 反向：真正静止的页签（最后变化早过门槛）必须落回 ✅ / 空，否则 🔄 常驻。
    #[test]
    fn a_quiet_tab_still_finishes() {
        assert_eq!(icon(1, false, DONE_QUIET_MS + 1), Some("✅"));
        assert_eq!(icon(1, true, DONE_QUIET_MS + 1), None);
    }

    /// OSC 7501 自报优先；从未上报才退回屏幕启发式；退出/加载仍压过自报。
    #[test]
    fn osc7501_status_priority() {
        use crate::session::{PROG_BLOCKED, PROG_DONE, PROG_ERROR, PROG_IDLE, PROG_WORKING};
        assert_eq!(icon_code_with_prog(0, false, false, ICON_DONE), ICON_DONE);
        assert_eq!(icon_code_with_prog(PROG_WORKING, false, false, ICON_DONE), ICON_BUSY);
        assert_eq!(icon_code_with_prog(PROG_BLOCKED, false, false, ICON_DONE), ICON_BLOCKED);
        assert_eq!(icon_code_with_prog(PROG_ERROR, false, false, ICON_DONE), ICON_WARN);
        assert_eq!(icon_code_with_prog(PROG_DONE, false, false, ICON_BUSY), ICON_DONE);
        assert_eq!(icon_code_with_prog(PROG_IDLE, false, false, ICON_BUSY), ICON_EMPTY);
        assert_eq!(icon_code_with_prog(PROG_DONE, true, false, ICON_DONE), ICON_ERR);
        assert_eq!(icon_code_with_prog(PROG_DONE, false, true, ICON_DONE), ICON_BUSY);
        assert_eq!(icon_from_code(ICON_BLOCKED), Some("❓"));
        assert_eq!(icon_from_code(ICON_WARN), Some("⚠"));
    }
}
#[cfg(test)]
mod frame_delay_tests {
use super::{frame_delay_ms, BUSY_FRAME_MS, IDLE_HEARTBEAT_MS, INTERACT_FRAME_MS};
    use eframe::egui;

    /// 帧间隔优先级：前台时交互（打字或滚动，不分档）> 输出在途 > 全静止。
    /// 顺序错了就是两个真实故障：交互判据排在 busy 之后 → 输出时打字回显仍按
    /// 100ms（延迟感）；busy 与静止混为一谈 → 输出在途时落回 500ms 心跳（字块
    /// 跳成慢动作）。
    #[test]
    fn priority_interact_over_busy_over_idle() {
        assert_eq!(frame_delay_ms(false, true, true), BUSY_FRAME_MS);
        assert_eq!(frame_delay_ms(false, false, true), IDLE_HEARTBEAT_MS);
        assert_eq!(frame_delay_ms(true, true, true), INTERACT_FRAME_MS);
        assert_eq!(frame_delay_ms(true, false, true), INTERACT_FRAME_MS);
        // 后台（窗口未激活）不分档：交互/输出/静止一律慢心跳。
        assert_eq!(frame_delay_ms(true, true, false), IDLE_HEARTBEAT_MS);
        assert_eq!(frame_delay_ms(false, true, false), IDLE_HEARTBEAT_MS);
        assert!(
            INTERACT_FRAME_MS < BUSY_FRAME_MS && BUSY_FRAME_MS < IDLE_HEARTBEAT_MS,
            "帧率档必须单调"
        );
        // 页签锁 30 FPS：最快档 33ms，且没有任何一档快于它。
        assert_eq!(INTERACT_FRAME_MS, 33, "帧率上限 = 30 FPS");
    }

    /// 窗口回到前台（任何方式）→ 抹当前页签 ✅；没拿回焦点的事件不算。
    #[test]
    fn window_activation_clears_done() {
        use super::window_activated_events;
        assert!(window_activated_events(&[egui::Event::WindowFocused(true)]));
        // 指针事件本来就不看（又不代表人在看屏幕）——有焦点事件就够了。
        assert!(window_activated_events(&[
            egui::Event::WindowFocused(true),
            egui::Event::PointerMoved(egui::pos2(1.0, 1.0)),
            egui::Event::PointerButton {
                pos: egui::pos2(10.0, 10.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ]));
        // 窗口本来就在前台（鼠标扫过/点一下，无焦点事件）→ 不抹。
        assert!(!window_activated_events(&[egui::Event::PointerMoved(
            egui::pos2(1.0, 1.0)
        )]));
        // 失焦帧（点到别的程序）→ 不抹。
        assert!(!window_activated_events(&[egui::Event::WindowFocused(false)]));
        assert!(!window_activated_events(&[]));
    }
}

#[cfg(test)]
mod tab_look_tests {
use super::{ClientApp, Color32};
    use eframe::egui::{Rect, Shape, Vec2, pos2};

    /// 相对亮度（sRGB 通道均值够用：只看「亮不亮」这一个维度）。
    fn lum(c: Color32) -> f32 {
        (c.r() as f32 + c.g() as f32 + c.b() as f32) / 3.0
    }

    /// 深色模式的选中页签必须一眼可见（用户反馈「深色状态下激活页签颜色不明显」）。
    /// 旧底色 rgb(42,44,52) 与面板底色 rgb(32,32,32) 只差十级灰，肉眼分不出。
    /// 现在钉三件事：选中比悬停亮、比面板底色亮得多（≥16 级）、且带蓝色调。
    #[test]
    fn dark_selected_tab_is_obvious() {
        let panel = Color32::from_rgb(32, 32, 32); // egui Dark 的 panel_fill
        let sel = ClientApp::tab_bg(Color32::from_gray(176), true, false, true);
        let hov = ClientApp::tab_bg(Color32::from_gray(176), false, true, true);
        let idle = ClientApp::tab_bg(Color32::from_gray(176), false, false, true);
        assert_eq!(idle, Color32::TRANSPARENT, "未选中页签不占地色");
        assert!(lum(sel) - lum(panel) >= 16.0, "选中底色要明显亮过面板底色");
        assert!(lum(sel) > lum(hov), "选中要比悬停更突出");
        assert!(
            sel.b() > sel.r() + 30,
            "选中底色带蓝调（{:?}），与面板的中性灰不同族",
            sel
        );
    }

    /// 浅色模式语义不变：选中 = egui 选中色（from_gray(176)），不画下边线。
    #[test]
    fn light_selected_tab_keeps_egui_selection_color() {
        let sel_fill = Color32::from_gray(176);
        assert_eq!(ClientApp::tab_bg(sel_fill, true, false, false), sel_fill);
        let r = Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(80.0, 20.0));
        assert!(ClientApp::tab_accent(false, true, r).is_none());
    }

    /// 强调下边线只在「深色 + 选中」时画，且落在色块底边内（不盖住页签文字）。
    #[test]
    fn accent_bar_only_for_dark_selected_tab() {
        let r = Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(80.0, 20.0));
        let bar = ClientApp::tab_accent(true, true, r).expect("深色选中页签要有下边线");
        let Shape::Rect(sh) = bar else {
            panic!("下边线应是矩形")
        };
        assert!(sh.rect.top() >= r.top() && sh.rect.bottom() <= r.bottom() + 0.01);
        assert!(sh.rect.height() >= 2.0, "至少 2px 高，否则细到看不见");
        assert_eq!(sh.rect.width(), r.width() - 16.0, "两端留白，不顶到页签角");
        assert!(ClientApp::tab_accent(true, false, r).is_none(), "未选中不画");
        assert!(ClientApp::tab_accent(false, true, r).is_none(), "浅色模式不画");
    }
}

#[cfg(test)]
mod watched_tests {
    use super::watched;

    /// 「人正看着」必须同时满足当前页签 + 应用在前台。这两条各自单独都会坑：
    /// 只看「当前页签」→ 失焦时当前页签跑完了不亮 ✅ 也不弹通知；
    /// 只看「应用在前台」→ 后台页签的完成被吃掉（那才是主体场景）。
    #[test]
    fn needs_both_current_and_foreground() {
        assert!(watched(true, true), "正在看当前页签");
        // 失焦：即使它是当前页签，人也不在屏幕前 → 不算已查看（本次需求）。
        assert!(!watched(true, false), "失焦的当前页签不该享有豁免");
        // 前台但切到别的页签了：那一页在屏幕上看不见 → 不豁免。
        assert!(!watched(false, true), "后台页签不该享有豁免");
        assert!(!watched(false, false));
    }

    /// 前台 → 失焦那一刻，「正看着」从 true 变 false（✅ 与完成通知随之解禁）；
    /// 回到前台立即恢复豁免。回归：曾经只有「是不是当前页签」一个条件。
    #[test]
    fn toggles_with_window_focus() {
        // 当前页签在后台跑完了：人失焦期间它既亮 ✅ 又能弹通知。
        assert!(!watched(true, false));
        // 人一回到窗口，立刻重新享有豁免（✅ 清掉、不再打扰）。
        assert!(watched(true, true));
    }
}

#[cfg(test)]
mod strip_scroll_btn_tests {
    use super::{strip_arrows, strip_arrow_scroll, strip_btn_reserve, TAB_SCROLL_BTN_W};

    /// 预留判据是「扣掉两端按钮**仍然**放不下」：刚好多出来能装下时不该预留，
    /// 否则会留下两个永远点不动的死按钮。
    #[test]
    fn reserve_only_when_content_still_overflows() {
        let two = TAB_SCROLL_BTN_W * 2.0;
        assert_eq!(strip_btn_reserve(400.0, 300.0), 0.0);
        assert_eq!(strip_btn_reserve(400.0, 400.0 - two), 0.0);
        assert_eq!(strip_btn_reserve(400.0, 400.0 - two + 1.0), two);
    }

    /// 视口窄到连按钮位都摆不下 → 不预留。按钮的职责是**不遮挡页签**，反过来
    /// 把仅剩的页签挤没了就本末倒置（这时只剩滚轮）。
    #[test]
    fn no_reserve_when_view_too_narrow() {
        let two = TAB_SCROLL_BTN_W * 2.0;
        assert_eq!(strip_btn_reserve(two + 47.0, 900.0), 0.0);
        assert_eq!(strip_btn_reserve(two + 48.0, 900.0), two);
    }

    /// 浮点残差：抵到两端时 off 与 max_off 差最后 1e-4 像素，没有容差按钮会赖着
    /// 不走（到头了还能点却不动）。
    #[test]
    fn float_residue_at_end_disables_that_side() {
        let (view_w, content_w) = (400.0, 700.0);
        let max_off = content_w - view_w;
        assert_eq!(strip_arrows(max_off - 1e-4, view_w, content_w), (true, false));
        assert_eq!(strip_arrows(1e-4, view_w, content_w), (false, true));
        assert_eq!(strip_arrows(12.0, 400.0, 380.0), (false, false));
    }

    /// 连点要能贴到两端，而不是在半路磨。
    #[test]
    fn repeated_clicks_land_on_the_ends() {
        let (view_w, content_w) = (300.0, 700.0);
        let mut off = 0.0;
        for _ in 0..20 {
            off = strip_arrow_scroll(off, view_w, content_w, false);
        }
        assert!((off - (content_w - view_w)).abs() < 0.01);
        for _ in 0..20 {
            off = strip_arrow_scroll(off, view_w, content_w, true);
        }
        assert!(off.abs() < 0.01);
    }
}

#[cfg(test)]
mod settings_accordion_tests {
    use super::{ClientApp as App, SETTINGS_SEC_IDS};
    use eframe::egui;

    /// 状态栏里“能点”的那条提示必须只靠文案识别：不能因为 update_latest 被清掉
    /// （下载完成 / 事件回来）就变成不能点，否则提示还在、手型却没了。
    #[test]
    fn update_hint_depends_on_text_only() {
        assert!(App::status_msg_is_update_hint("发现新版本 v0.2.0（当前 0.1.0）…"));
        assert!(App::status_msg_is_update_hint("新版本已就绪，重启一下即生效"));
        assert!(!App::status_msg_is_update_hint("正在检查更新…"));
        assert!(!App::status_msg_is_update_hint("已启动 2 个会话 · pi v0.1.0"));
    }

    /// 底栏只留更新提示与真需要处理的消息；操作回执不占一行。
    #[test]
    fn status_bar_shows_only_essential_messages() {
        assert!(App::status_msg_is_essential("发现新版本 v0.2.0，点这条跳设置页下载"));
        assert!(App::status_msg_is_essential("保存配置失败: 磁盘已满"));
        assert!(App::status_msg_is_essential("目录不存在: D:\\gone"));
        assert!(!App::status_msg_is_essential("已复制选中的文本"));
        assert!(!App::status_msg_is_essential("已收起设置"));
        assert!(!App::status_msg_is_essential("正在检查更新…"));
    }

    /// 一帧的结果：这一帧真正画了正文的块 + 各块标题行可点的位置。
    struct FrameOut {
        drawn: Vec<&'static str>,
        hits: Vec<(&'static str, egui::Pos2)>,
    }

    /// 直接改某块的底层 `CollapsingState`（走 header 用的同一个 id 口径）。
    fn force_state(ui: &egui::Ui, id_salt: &str, open: bool) {
        let mut st = egui::containers::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            App::settings_section_id(ui, id_salt),
            false,
        );
        st.set_open(open);
        st.store(ui.ctx());
    }

    fn raw_input(t: f64, click: Option<(egui::Pos2, bool)>) -> egui::RawInput {
        let mut raw = egui::RawInput {
            time: Some(t),
            predicted_dt: 0.1, // 本软件锁 10 FPS：一帧 100ms
            ..Default::default()
        };
        if let Some((pos, pressed)) = click {
            raw.events.push(egui::Event::PointerMoved(pos));
            raw.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        raw
    }

    /// 模拟一帧设置页：按 keep 渲染三块，并把「点了标题」的记账做了（同
    /// `note_settings_sec_clicked`：那个要 `&mut ClientApp`，这里只能照它的语义改
    /// 同一个 keep 变量）。
    fn frame(
        ctx: &egui::Context,
        keep: &mut Option<&'static str>,
        input: egui::RawInput,
    ) -> FrameOut {
        let mut out = FrameOut {
            drawn: vec![],
            hits: vec![],
        };
        let o = ctx.run_ui(input, |ui| {
            for id in SETTINGS_SEC_IDS {
                let top = ui.cursor().min;
                let want = App::settings_section(
                    ui,
                    id,
                    *keep == Some(id),
                    format!("标题 {id}"),
                    |ui| {
                        out.drawn.push(id);
                        ui.label("这一块正文");
                    },
                );
                if let Some(want_open) = want {
                    *keep = want_open.then_some(id);
                    ui.ctx().request_repaint();
                }
                // 标题行就是这块的顶部一行：测试用空字体，标题行高 18px，往里 3px
                // 必落在标题行里。
                out.hits.push((id, top + egui::vec2(3.0, 3.0)));
            }
        });
        o.drop_without_applying_deltas();
        out
    }

    fn test_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty()); // 不加载字体，测试快
        ctx
    }

    /// 我们算的 id 必须**就是** `CollapsingHeader` 内部用的那个。口径一旦对不上，
    /// 我们动它的展开动画它读不到，「只留一块」就漏了（能同时展开好几块）。旧实现
    /// 栽在这：`make_persistent_id(id_salt)` 哈希的是字符串本身，而 egui 是先把 salt
    /// 压成 u64（`IdSalt`）再哈希，且 header 还自带一层 `ui.vertical` 子 ui。
    #[test]
    fn header_id_matches_our_id() {
        egui::__run_test_ui(|ui| {
            for id in SETTINGS_SEC_IDS {
                let resp = egui::CollapsingHeader::new("标题").id_salt(id).show(ui, |_| {});
                assert_eq!(
                    resp.header_response.id,
                    App::settings_section_id(ui, id),
                    "settings_section_id 与 header 的 id 对不上（egui 改了 id 口径？）"
                );
            }
        });
    }

    /// 手风琴的唯一真相是 keep：不管底层 `CollapsingState` 里同时存着几个 true
    /// （老记忆、手工改 memory），这一帧也只能画出一块；收起要硬切，不留动画尾巴。
    #[test]
    fn only_keep_section_body_is_drawn() {
        let ctx = test_ctx();
        let mut keep: Option<&'static str> = Some(SETTINGS_SEC_IDS[2]);
        // 先人为把前两块都置成展开（模拟状态残留）。
        let o = ctx.run_ui(raw_input(0.1, None), |ui| {
            for id in &SETTINGS_SEC_IDS[..2] {
                force_state(ui, id, true);
            }
        });
        o.drop_without_applying_deltas();

        let mut t = 0.1;
        let out = frame(&ctx, &mut keep, raw_input(t, None));
        assert_eq!(out.drawn, [SETTINGS_SEC_IDS[2]], "残留的两块没收掉");

        // keep = None（三块全收起）→ 一个都不许画。
        keep = None;
        t += 0.1;
        let out = frame(&ctx, &mut keep, raw_input(t, None));
        assert!(out.drawn.is_empty(), "全收起时仍画着：{:?}", out.drawn);

        // keep = 第一块 → 只有第一块，且后续几帧也不许冒出第二块。
        keep = Some(SETTINGS_SEC_IDS[0]);
        for i in 0..4 {
            t += 0.1;
            let out = frame(&ctx, &mut keep, raw_input(t, None));
            assert!(
                out.drawn.len() <= 1,
                "第 {i} 帧画了 {:?}（同一时刻只能有一块）",
                out.drawn
            );
            assert_eq!(out.drawn, [SETTINGS_SEC_IDS[0]]);
        }
    }

    /// 端到端回归：A 开着时点 B 的标题，**任何一帧都只能画出一块正文**；再点一次
    /// 当前那块 → 全收起。正好钉住两个坑：① id 口径对不上（收起的块照旧画着，能同时
    /// 展开好几块）；② 收起的块跟着 egui 的收起动画再画 ~0.2s（10 FPS 下整整一帧
    /// 「刚收的和刚开的都在」）。
    #[test]
    fn clicking_header_never_shows_two_bodies() {
        let ctx = test_ctx();
        let (a, b) = (SETTINGS_SEC_IDS[0], SETTINGS_SEC_IDS[1]);
        let mut keep: Option<&'static str> = Some(a);
        let mut t = 0.0;
        // 先跑几帧把布局和展开动画稳住，并记下标题行的位置（布局稳了才点得准）。
        let mut out = FrameOut {
            drawn: vec![],
            hits: vec![],
        };
        for _ in 0..4 {
            t += 0.1;
            out = frame(&ctx, &mut keep, raw_input(t, None));
            assert_eq!(out.drawn, [a], "稳帧只应有 A 展开");
        }
        let hit = |o: &FrameOut, id: &'static str| o.hits.iter().find(|(i, _)| *i == id).unwrap().1;

        // 点 B：egui 的「点击」是松手那一帧才成立，所以按下/松开分两帧。
        for pressed in [true, false] {
            t += 0.1;
            let o = frame(&ctx, &mut keep, raw_input(t, Some((hit(&out, b), pressed))));
            assert!(
                o.drawn.len() <= 1,
                "点 B 的第 {pressed} 帧画了 {:?}（只能有一块）",
                o.drawn
            );
        }
        assert_eq!(keep, Some(b), "点 B 之后该由 B 独占");
        // 接下来几帧：A 必须立刻收掉，只剩 B 的正文。
        for i in 0..4 {
            t += 0.1;
            out = frame(&ctx, &mut keep, raw_input(t, None));
            assert!(
                out.drawn.len() <= 1,
                "切到 B 后的第 {i} 帧画了 {:?}（只能有一块）",
                out.drawn
            );
            assert_eq!(out.drawn, [b]);
        }

        // 再点 B（当前展开的那块）→ 全收起，之后不许再有正文。
        for pressed in [true, false] {
            t += 0.1;
            let o = frame(&ctx, &mut keep, raw_input(t, Some((hit(&out, b), pressed))));
            assert!(o.drawn.len() <= 1, "收起 B 时画了 {:?}", o.drawn);
        }
        assert_eq!(keep, None, "再点一次当前块 = 全收起");
        for i in 0..3 {
            t += 0.1;
            let o = frame(&ctx, &mut keep, raw_input(t, None));
            assert!(o.drawn.is_empty(), "全收起后第 {i} 帧仍画了 {:?}", o.drawn);
        }
    }


    /// 「哪块开着」要跨重启记住：写进去再读出来是同一块；全收起也能记。
    #[test]
    fn open_sec_persists() {
        egui::__run_test_ctx(|ctx| {
            // 首次：没有任何记录（外层 None = 从没展开过）。
            assert_eq!(App::load_open_settings_sec(ctx), None);
            App::save_open_settings_sec(ctx, Some(SETTINGS_SEC_IDS[1]));
            assert_eq!(
                App::load_open_settings_sec(ctx),
                Some(Some(SETTINGS_SEC_IDS[1]))
            );
            // 全收起也要能存（否则每次进来都回退成上次那块）。
            App::save_open_settings_sec(ctx, None);
            assert_eq!(App::load_open_settings_sec(ctx), Some(None));
            // 非法 id（老版本遗留）当全收起，不 panic。
            ctx.data_mut(|d| {
                d.insert_persisted(egui::Id::new(App::OPEN_SEC_KEY), Some("旧区块".to_string()))
            });
            assert_eq!(App::load_open_settings_sec(ctx), Some(None));
        });
    }
}

#[cfg(test)]
mod restore_coords_tests {
    use super::{
        offset_to_show, restore_coords, strip_geom, strip_offset, tab_close_indices,
        tab_cycle_target, tab_wheel_steps, tab_wheel_target, CloseScope, StripMetrics, Tab,
        TabKind, CLOSE_GAP, CLOSE_GLYPH, CLOSE_HIT_PAD_X, CLOSE_HIT_PAD_Y, SETTINGS_WIN,
        SETTINGS_WIN_MARGIN,
    };
    use eframe::egui;

    /// 回归：Ctrl+(Shift+)Tab 只在页签之间循环，不得落到首页。
    ///
    /// 旧实现是 `(current ± 1) % tabs.len()`，候选集里混进了 `Home`（下标 0）
    /// 和 `Settings`（当时是常驻页签），于是「从项目 A 按 Ctrl+Tab」直接
    /// 回到首页。设置现在已经不是页签（右下角浮层，见 settings_button），
    /// 于是候选集只剩会话/占位页签，首页仍必须排除在外。
    #[test]
    fn tab_cycle_never_lands_on_home() {
        // 真实布局：Home 在 0，其余是会话/占位页签。
        let tabs = vec![Tab::Home, Tab::Placeholder { title: "A 重启中".into() }];
        // 首页 → 前进进页签区第一个，后退进最后一个（都不是首页）
        assert_eq!(tab_cycle_target(&tabs, 0, true), Some(1));
        assert_eq!(tab_cycle_target(&tabs, 0, false), Some(1));
        // 在页签区里循环：只有它一个候选，原地不动，且绝不去 0
        assert_eq!(tab_cycle_target(&tabs, 1, true), Some(1));
        assert_eq!(tab_cycle_target(&tabs, 1, false), Some(1));

        // 多个页签：在**页签之间**环回，不经过首页
        let tabs = vec![
            Tab::Home,
            Tab::Placeholder { title: "A".into() },
            Tab::Placeholder { title: "B".into() },
            Tab::Placeholder { title: "C".into() },
        ];
        assert_eq!(tab_cycle_target(&tabs, 1, true), Some(2));
        assert_eq!(tab_cycle_target(&tabs, 2, true), Some(3));
        assert_eq!(tab_cycle_target(&tabs, 3, true), Some(1), "末尾要回卷到第一个页签，而不是首页");
        assert_eq!(tab_cycle_target(&tabs, 1, false), Some(3), "后退回卷也不落首页");
        assert_eq!(tab_cycle_target(&tabs, 3, false), Some(2));

        // 满页遍历一圈，一次都不许出现 0（首页）
        let mut cur = 0usize;
        for _ in 0..12 {
            cur = tab_cycle_target(&tabs, cur, true).unwrap();
            assert!((1..=3).contains(&cur), "Ctrl+Tab 落到了非页签下标 {cur}");
        }
    }

    /// 回归：页签栏滚轮一格切一页，**首页也在环里**（Ctrl+Tab 的排除规则不适用）。
    #[test]
    fn tab_wheel_switches_including_home() {
        use crate::terminal::Wheel;
        let tabs = vec![
            Tab::Home,
            Tab::Placeholder { title: "A".into() },
            Tab::Placeholder { title: "B".into() },
            Tab::Placeholder { title: "C".into() },
        ];
        assert_eq!(tab_wheel_steps(Wheel { notches: 1.0, pad: 0.0 }), -1, "向上滚回前面的页签");
        assert_eq!(tab_wheel_steps(Wheel { notches: -1.0, pad: 0.0 }), 1, "向下滚去后面的页签");
        assert_eq!(tab_wheel_steps(Wheel { notches: 0.0, pad: 40.0 }), -1);
        assert_eq!(tab_wheel_steps(Wheel { notches: 0.0, pad: 1000.0 }), -8, "洪泛要封顶");
        assert_eq!(tab_wheel_target(&tabs, 1, 1), Some(2));
        assert_eq!(tab_wheel_target(&tabs, 2, 1), Some(3));
        assert_eq!(tab_wheel_target(&tabs, 3, 1), Some(0), "末尾再往前回首页");
        assert_eq!(tab_wheel_target(&tabs, 0, -1), Some(3), "首页再往后回末尾页签");
        assert_eq!(tab_wheel_target(&tabs, 0, 1), Some(1));
        assert_eq!(tab_wheel_target(&[Tab::Home], 0, 1), Some(0));
        assert_eq!(tab_wheel_target(&[], 0, 1), None);
    }

    /// 右键批量关闭：首页永不参与；左/右以右键点中的页签为界（不含它自己）。
    #[test]
    fn close_scope_targets_sessions_only() {
        let ids = |scope, clicked, len| {
            tab_close_indices(scope, clicked, len)
                .collect::<Vec<_>>()
        };
        // H A B C D：右键 C(3)
        assert_eq!(ids(CloseScope::All, 3, 5), vec![1, 2, 3, 4]);
        assert_eq!(ids(CloseScope::Left, 3, 5), vec![1, 2]);
        assert_eq!(ids(CloseScope::Right, 3, 5), vec![4]);
        // 边界：最左没有左侧、最右没有右侧、只剩首页时没有可关项。
        assert!(ids(CloseScope::Left, 1, 5).is_empty());
        assert!(ids(CloseScope::Right, 4, 5).is_empty());
        assert!(ids(CloseScope::All, 0, 1).is_empty());
    }

    /// 没有项目页签时（只剩首页；设置是浮层不是页签）→ 按键不做事，不能
    /// panic 也不能乱跳。
    #[test]
    fn tab_cycle_noop_without_session_tabs() {
        let tabs = vec![Tab::Home];
        assert_eq!(tab_cycle_target(&tabs, 0, true), None);
        assert_eq!(tab_cycle_target(&tabs, 0, false), None);
        // 越界的 current（理论上不会出现）也不许 panic
        assert_eq!(tab_cycle_target(&tabs, 99, true), None);
    }

    /// 页签栏横向排布：宽度公式 = 图标槽 + 间距 + 标题 + 间距 + ×（占位页签无 ×），
    /// 不足最小宽度的按最小宽度算，页签之间再加一个 gap。
    ///
    /// 这份数字同时决定「内容有多宽」（裁剪范围）和「当前页签在哪」（跟随滚动），
    /// 与绘制共用一份常量 TAB_GAP，改一处就够。
    #[test]
    fn strip_geom_lays_tabs_out_left_to_right() {
        let m = StripMetrics { slot_w: 16.0, close_w: 8.0, min_width: 60.0, gap: 8.0, pad: 4.0 };
        // 两个会话页签（标题宽 30）+ 间隔。
        let g = strip_geom(&[(2, 30.0, true), (3, 30.0, true)], m);
        // 单页签 = 16+4+30+4+8 = 62 ≥ 最小 60 → 62 + pad 4 = 66。
        assert_eq!(g.spans, vec![(2, 0.0, 66.0), (3, 74.0, 66.0)]);
        assert_eq!(g.content_w, 140.0);
        // 短标题按最小宽度兜底（32+4=36 < 60 → 60+4 = 64），不缩成一小条。
        let g = strip_geom(&[(2, 4.0, true)], m);
        assert_eq!(g.spans, vec![(2, 0.0, 64.0)]);
        assert_eq!(g.content_w, 64.0);
// 占位页签没有 ×：自然宽度少「一个间距 + ×」，但最小宽度只少一个间距。
        let g = strip_geom(&[(2, 30.0, false)], m);
        assert_eq!(g.spans, vec![(2, 0.0, 60.0)]);
        // 空会话区 → 没有页签、内容宽 0（滚动范围自然为 0）。
        let g = strip_geom(&[], m);
        assert!(g.spans.is_empty());
        assert_eq!(g.content_w, 0.0);
    }

    /// 滚动跟随：当前页签必须留在视口里；已经装得下时不得乱动。
    #[test]
    fn offset_to_show_keeps_active_tab_visible() {
        // 视口 100、内容 300 → 偏移范围 [0, 200]。
        let f = |off, x, w| offset_to_show(off, 100.0, 300.0, x, w);
        // 已经可见 → 不动。
        assert_eq!(f(50.0, 60.0, 60.0), 50.0);
        // 在左边之外 → 贴左（当前页签紧跟左缘）。
        assert_eq!(f(150.0, 40.0, 60.0), 40.0);
        // 右缘出界 → 右缘贴视口右缘（180 + 60 - 100）。
        assert_eq!(f(10.0, 180.0, 60.0), 140.0);
        // 越界的旧偏移先夹进范围再判断（页签被关掉后偏移可能超界）：夹到 200 后
        // 当前页签落在左边之外 → 贴它的左缘（可见性优先）。
        assert_eq!(f(9999.0, 60.0, 60.0), 60.0);
        // 负偏移先夹到 0；右缘仍超界时只能贴到最大偏移（末尾那点露不全是
        // 内容比视口只多一点的必然结果，不许给出越界偏移）。
        assert_eq!(f(-50.0, 250.0, 60.0), 200.0);
        // 内容比视口窄 → 无处可滚，恒为 0。
        assert_eq!(offset_to_show(80.0, 100.0, 60.0, 0.0, 60.0), 0.0);
        // 单个页签比视口还宽 → 贴左（前缀可见），不许算出越界偏移。
        assert_eq!(f(100.0, 0.0, 300.0), 0.0);
    }

    #[test]
    fn restore_indices_skip_exited_tabs() {
        use TabKind::*;
        // 设置已不是页签：恢复数组 = [Home, B, D]（A 已退出不恢复），
        // 第二个返回值（旧的 settings_pos）恒为 0，只为兼容配置字段。
        let kinds = [Home, Gone, Alive, Alive];
        assert_eq!(restore_coords(&kinds, 2), (1, 0)); // B → 1
        assert_eq!(restore_coords(&kinds, 3), (2, 0)); // D → 2
        assert_eq!(restore_coords(&kinds, 1), (1, 0)); // 已退出 → 邻位（正好是 B）
        assert_eq!(restore_coords(&kinds, 0), (0, 0)); // Home → 0
        // 没开过项目：坐标就是 [Home]。
        let kinds = [Home];
        assert_eq!(restore_coords(&kinds, 0), (0, 0));
    }

    /// 回归：**滚轮拨得动页签条**（此前的 bug）。
    ///
    /// 旧实现每帧都拿当前页签跑 `offset_to_show` 把它抅回视野，于是只要当前
    /// 页签被拨出视野（当前页签是左边那个时，直接恒为 0）滚轮就完全失灵，
    /// 看着就是「页签怎么都滚不动」。新语义：拨轮接管并关掉跟随，直到切页 /
    /// 改窗口宽度才重新武装。
    #[test]
fn wheel_scrolls_even_when_active_tab_is_out_of_view() {
        // 视口 100、内容 300 → 可滚范围 [0, 200]。
        let (view_w, content_w) = (100.0f32, 300.0f32);
        // 当前页签在最左（x = 0, w = 60）且正在跟随：拨轮向下 → 偏移必须真的动。
        let (off, follow) = strip_offset(0.0, -30.0, true, view_w, content_w, Some((0.0, 60.0)));
        assert_eq!(off, 30.0, "滚轮应把偏移推下去（旧实现恒为 0）");
        assert!(!follow, "拨过轮就不该再抢镜头");
        // 继续拨（当前页签已在视野外）→ 照拨不误，不被抅回去。
        let (off2, _) = strip_offset(off, -30.0, follow, view_w, content_w, Some((0.0, 60.0)));
        assert_eq!(off2, 60.0);
        // 反向拨 → 滚回来；到头就停。
        let (back, _) = strip_offset(off2, 300.0, follow, view_w, content_w, Some((0.0, 60.0)));
        assert_eq!(back, 0.0);
        // 没有轮子输入 + 仍在跟随 → 维持「当前页签在视野内」（切页靠它）。
        let (pinned, follow2) = strip_offset(0.0, 0.0, true, view_w, content_w, Some((250.0, 40.0)));
        assert_eq!(pinned, 190.0, "当前页签在右缘外 → 贴右缘（250+40-100）");
        assert!(follow2, "没拨轮就保持跟随");
    }

    /// 跟随只在重新武装时生效：切页（current 变）或视口改宽后，当前页签必须
    /// 回到视野内；用户自己拨的偏移不被推翻。
    #[test]
    fn follow_rearms_on_tab_change() {
        let m = StripMetrics { slot_w: 16.0, close_w: 8.0, min_width: 60.0, gap: 8.0, pad: 4.0 };
        let g = strip_geom(&[(2, 30.0, true), (3, 30.0, true), (4, 30.0, true), (5, 30.0, true)], m);
        let view_w = 100.0f32;
        let (_, _, w) = g.spans[3];
        let x_last = g.spans[3].1;
        // 用户把偏移拨到 180（只看最后两个页签），此时 current 仍是 2（最左），
        // 跟随已被滚轮关掉 → 原样保留，**不**被当前页签拽回去。
        let (off, follow) =
            strip_offset(180.0, 0.0, false, view_w, g.content_w, Some((0.0, g.spans[0].2)));
        assert!(!follow);
        assert_eq!(off, 180.0, "拨出来的偏移不该被当前页签抅回去");
        // 切到中间那个页签 → 调用方重新武装 → 滚回它那一侧（而不是维持 180）。
        let (_, x_mid, w_mid) = g.spans[1];
        let (shown, _) = strip_offset(off, 0.0, true, view_w, g.content_w, Some((x_mid, w_mid)));
        assert!(
            shown <= x_mid + 1.0 && shown + view_w >= x_mid + w_mid - 1.0,
            "跟随后当前页签应在视野内（shown={shown} x={x_mid} w={w_mid}）"
        );
        assert!(shown < off, "切到中间页签应向左滚回（而不是维持 180）");
        // 切到最后一个页签 → 贴视口右缘（内容末尾那截露不全就不叫跟随）。
        let (shown_last, _) =
            strip_offset(off, 0.0, true, view_w, g.content_w, Some((x_last, w)));
        assert_eq!(shown_last, g.content_w - view_w, "末尾页签应贴右缘");
    }

    // ── 设置浮层窗口（右下角按钮 + 可关闭/可拖动）──────────────────────────

    /// 没拖过 → 贴右下角；且不压住页签栏/状态栏之外的东西。
    ///
    /// 旧版设置是常驻页签（不可关不可拖），位置这一路根本不存在——这条测试
    /// 钉的是「默认落点」：窗口右上角必须落在内容区右下角以内，否则一打开
    /// 就有一截在窗口外，用户得先找窗口。
    /// 状态栏提示与右下角按钮共用同一条「刚打开」标记：这一帧的点击不能被
    /// 当成「点窗外收起」，否则浮层刚打开就瞬间关掉。
    #[test]
    fn opening_settings_suppresses_outside_click_this_frame() {
        let mut app = settings_win_app(None);
        assert!(!app.settings_just_opened);
        app.open_settings();
        assert!(app.settings_open && app.settings_just_opened);
        assert!(std::mem::take(&mut app.settings_just_opened));
        assert!(!app.settings_just_opened);
    }

    #[test]
    fn settings_window_defaults_to_bottom_right() {
        let app = settings_win_app(None);
        let bounds = egui::Rect::from_min_size(egui::pos2(0.0, 30.0), egui::vec2(1000.0, 700.0));
        let p = app.settings_win_pos_of(bounds);
        let win = egui::Rect::from_min_size(p, egui::vec2(SETTINGS_WIN.w, SETTINGS_WIN.h));
        assert!(
            bounds.contains_rect(win),
            "默认位置必须整窗可见（win={win:?} bounds={bounds:?}）"
        );
        // 窗口右下角 = 内容区右下角再让开一圈
        assert!((win.right() - (bounds.right() - SETTINGS_WIN_MARGIN)).abs() < 0.5);
        assert!((win.bottom() - (bounds.bottom() - SETTINGS_WIN_MARGIN)).abs() < 0.5);
    }

    /// 拖过 → 用存下的位置；但窗口缩到装不下时必须夹回可见范围（否则用户
    /// 下次打开设置「什么都没弹出来」）。
    #[test]
    fn settings_window_keeps_dragged_pos_but_stays_visible() {
        let app = settings_win_app(Some([120.0, 200.0]));
        let bounds = egui::Rect::from_min_size(egui::pos2(0.0, 30.0), egui::vec2(1000.0, 700.0));
        assert_eq!(app.settings_win_pos_of(bounds), egui::pos2(120.0, 200.0));

        // 窗口缩到 400×300：老位置在窗口外 → 夹回「至少露出标题栏」。
        let small = egui::Rect::from_min_size(egui::pos2(0.0, 30.0), egui::vec2(400.0, 300.0));
        let p = app.settings_win_pos_of(small);
        assert!(p.x <= small.right() - 120.0, "右端至少留一条标题栏（x={}）", p.x);
        assert!(p.y <= small.bottom() - 40.0, "底端至少留一条标题栏（y={}）", p.y);
        // 也不能夹到彻底看不见（左/上溢出的上限是「窗口宽度 - 40」）。
        assert!(p.x >= small.left() + 40.0 - SETTINGS_WIN.w);
        assert!(p.y >= small.top());
    }

    /// 页签关闭按钮：× 前固定留一格空格，且命中区比字形大。
    ///
    /// 用户原话：「页签后的 x 改 ❌ 增大点击命中率 注意左侧有个空格」，后又要求
    /// 把字形改回 ×——字形只影响「看得见」，命中区放大才是「点得中」；左边那格
    /// 空格防止 × 贴在标题最后一个字上（想点关闭点到标题 = 切页，反之误关）。
    #[test]
    fn close_button_has_a_space_and_a_bigger_hit_area() {
        assert_eq!(CLOSE_GLYPH, "×");
        // 排版常量本身就是常量断言，写进 const 块让编译期就钉住（clippy 也会
        // 提示「这个断言值是常量」——搬进 const 块正是它建议的做法）。
        const { assert!(CLOSE_GAP > 0.0, "× 左边必须有间距") };
        const { assert!(CLOSE_HIT_PAD_X > 0.0 && CLOSE_HIT_PAD_Y > 0.0, "命中区必须外扩") };
        // 外扩后的命中区宽度 = 字形 + 左右各一份 + 左边那格空格。× 只是个细叉，
        // 字形宽按 ~8px 估；所以不必强求「两倍」——两条一起看：总宽 ≥ 24px，
        // 且 ≥ 字形的 1.6 倍。
        const {
            let glyph_w = 14.0;
            assert!(glyph_w + CLOSE_HIT_PAD_X * 2.0 + CLOSE_GAP >= 24.0, "命中区太窄");
            assert!(
                glyph_w + CLOSE_HIT_PAD_X * 2.0 + CLOSE_GAP >= glyph_w * 1.6,
                "命中区应当明显大于字形"
            );
            // 上下也要撑开：页签只有一行，命中区高度 = 行高 + 上下各一份。
            let row_h = 14.0;
            assert!(row_h + CLOSE_HIT_PAD_Y * 2.0 >= 24.0, "命中区高度太矮");
        }
    }

    /// 造一个只用来算位置的最小 ClientApp。
    fn settings_win_app(pos: Option<[f32; 2]>) -> super::ClientApp {
        let mut config = crate::config::Config::default();
        config.settings.settings_win_pos = pos;
        super::ClientApp {
            config,
            tabs: vec![Tab::Home],
            current: 0,
            settings_open: false,
            settings_just_opened: false,
            settings_win_pos: egui::Pos2::ZERO,
            screen: super::Screen::Main,
            selected_project: 0,
            settings_command: String::new(),
            settings_commands: Vec::new(),
            settings_new_command: String::new(),
            done_quiet_edit: String::new(),
            key_recording: false,
            settings_edit_idx: None,
            settings_edit_buffer: String::new(),
            settings_tool_dirs: Vec::new(),
            settings_new_tool_dir: String::new(),
            status: None,
            config_path: std::path::PathBuf::new(),
            term_focused: false,
            update_latest: None,
            check_tx: std::sync::mpsc::channel().0,
            update_rx: std::sync::mpsc::channel().1,
            download_progress_rx: None,
            dl_progress: None,
            downloading: false,
            cancel_download: Default::default(),
            update_done: false,
            update_final: None,
            tools: Vec::new(),
            tool_tx: std::sync::mpsc::channel().0,
            tool_rx: std::sync::mpsc::channel().1,
            tool_cancel: Vec::new(),
            input: None,
            confirm: None,
            close_confirmed: false,
            redraw_tx: std::sync::mpsc::sync_channel(1).0,
            theme_settle_at: None,
            drag_tab: None,
            drag_project: None,
            drag_command: None,
            pending_launch: Vec::new(),
            spawning: Vec::new(),
            spawn_rx: None,
            pending_restore: Vec::new(),
            restore_active: None,
            tab_scroll_x: 0.0,
            tab_scroll_follow: true,
            tab_scroll_follow_at: 0,
            tab_scroll_view_w: -1.0,
            restore_slots: Vec::new(),
            last_term_size: (80, 24),
            titlebar_hwnd: 0,
            last_theme_dark: true,
            titlebar_restore_at: None,
            last_config_save: std::time::Instant::now(),
            last_update_check: std::time::Instant::now(),
            update_interval_edit: String::new(),
            config_save_failed: false,
            ctx: egui::Context::default(),
            dir_exists_cache: Default::default(),
            title_width_cache: Default::default(),
            tab_metrics: None,
            pi_models: Default::default(),
            omp_models: Default::default(),
            opencode_models: Default::default(),
            opencode_load_err: None,
            opencode_default_model: String::new(),
            model_settings_tab: 0,
            open_settings_sec: None,
            settings_sec_loaded: false,
            provider_name_edit: None,
            model_num_edit: None,
            bg_frame: 0,
            search_query: String::new(),
            pending_relaunch: Vec::new(),
            wheel: Default::default(),
            title_wheel_hit: false,
            panic_streak_logic: 0,
            panic_streak_ui: 0,
        }
    }
}


#[cfg(all(test, windows))]
mod vscode_tests {
    use super::ClientApp;

    #[test]
    fn spaced_dir_passes_through_for_quotes() {
        assert_eq!(ClientApp::cmd_arg(r"D:\AI\with space dir\test"), r"D:\AI\with space dir\test");
        assert_eq!(ClientApp::cmd_arg(r"D:\AI\with space\foo&bar"), r"D:\AI\with space\foo&bar");
    }

    #[test]
    fn specials_escaped_only_without_whitespace() {
        assert_eq!(ClientApp::cmd_arg(r"D:\AI\foo&bar"), r"D:\AI\foo^&bar");
        assert_eq!(ClientApp::cmd_arg(r"D:\AI\a|b<c>d(x)"), r"D:\AI\a^|b^<c^>d^(x^)");
        assert_eq!(ClientApp::cmd_arg(r"D:\AI\caret^char"), r"D:\AI\caret^^char");
        assert_eq!(ClientApp::cmd_arg(r"D:\p"), r"D:\p");
    }
}

#[cfg(all(test, windows))]
mod update_tests {
    use super::{
        current_proxy, asset_table_from_json, assets_from_html, candidate_chains, exe_asset_from_html,
        proxy_port_open, set_net_override, NetOverride,
        extract_zip, fetch_release_assets, fetch_release_list, find_exe_in_stage,
        is_plausible_tag, parse_release_list, parse_tag, download_tool_archive,
        parse_version_token, pick_release_tag_with_assets, pick_tool_assets, purge_other_shards,
        shard_fp, sync_tree, tag_probes, tar_bin, tool_asset_names, tool_exe_candidates,
        tool_fresh_dir_in, tool_entry_kind, ToolEntryKind as K,
        version_newer, win_arch, AssetTable, ClientApp, Probe, ProbeKind, ReleaseEntry, ToolErr,
        GH_MIRRORS, TOOL_SPECS,
    };
    use std::path::PathBuf;

    /// 自动下载 pi / opencode 必须复用按钮那套判定：有新版 → 更新现在跑的那份；
    /// 本机未安装 → 自动装到本软件目录；已装且已是最新 → 不重复下载。
    #[test]
    fn auto_tool_download_follows_entry_kind() {
        // 有新版：无论是否装在本软件目录，都升级当前那份
        assert_eq!(tool_entry_kind(true, false, true, true), K::Update);
        assert_eq!(tool_entry_kind(true, false, false, true), K::Update);
        // 未安装：自动装到本软件目录
        assert_eq!(tool_entry_kind(false, true, false, true), K::InstallFresh);
        // 已是最新且本软件目录里有：不动
        assert_eq!(tool_entry_kind(false, false, true, true), K::None);
        // 装在别处且已是最新：自动下载不额外另装一份（只有手动按钮才给这个入口）
        assert_eq!(tool_entry_kind(false, false, false, true), K::InstallFresh);
    }

    /// 临时探针：跑真实网络下的完整工具下载管线，定位「下载失败」到底断在哪一环。
    #[test]
    #[ignore = "要真联网，手动跑"]
    fn live_tool_download_pipeline() {
        for spec in TOOL_SPECS.iter() {
        println!("\n##### 工具 = {} repo={} #####", spec.label, spec.repo);

        let probes = tag_probes(spec.repo);
        println!("tag 源数 = {}（池 {} 个）", probes.len(), probes.iter().filter(|p| p.pool).count());

        let tag = String::from(match spec.id {
            "pi" => "v0.99.2",
            _ => "v1.18.34",
        });
        println!("\n--- 1) fetch_release_assets({}) ---", tag);
        match fetch_release_assets(spec.repo, &tag) {
            Ok((src, t)) => println!("  OK 来源={} 资产 {} 项", src, t.len()),
            Err(e) => println!("  ERR {}", e),
        }

        println!("\n--- 2) fetch_release_list（tag 自愈兼底）---");
        match fetch_release_list(spec.repo) {
            Ok(rs) => {
                println!("  OK {} 个 release", rs.len());
                let names = tool_asset_names(spec);
                match pick_release_tag_with_assets(&rs, &names) {
                    Some(t) => println!("  锚定 tag = {}", t),
                    None => println!("  锚定失败：没有任何 release 带 Windows 压缩包"),
                }
            }
            Err(e) => println!("  ERR {}", e),
        }

        println!("\n--- 3) download_tool_archive 真下载 ---");
        let dir = std::env::temp_dir().join(format!("tuipm_live_probe_{}", spec.id));
        let _ = std::fs::create_dir_all(&dir);
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::spawn(move || {
            let (a, b) = rx.recv().unwrap_or((0, 0));
            println!("  进度回执收到: {} / {}", a, b);
        });
        match download_tool_archive(spec, &tag, &dir, &tx, &cancel) {
            Ok((zip, size, url)) => {
                println!("  OK 下载 {} 字节 tag={}", size, url);
                // 4) 解压 + 找主 exe + 安装（后半段管线）
                let stage = dir.join("stage");
                let _ = std::fs::remove_dir_all(&stage);
                println!("\n--- 4) extract_zip ---");
                match extract_zip(&zip, &stage) {
                    Ok(()) => println!("  OK 解压完成"),
                    Err(e) => {
                        println!("  ERR 解压失败: {}", e);
                        let _ = std::fs::remove_dir_all(&dir);
                        return;
                    }
                }
                println!("\n--- 5) find_exe_in_stage({}) ---", spec.exe_name);
                match find_exe_in_stage(&stage, spec.exe_name) {
                    Some(exe) => println!(
                        "  OK {}  ({} 字节)",
                        exe.display(),
                        std::fs::metadata(&exe).map(|m| m.len()).unwrap_or(0)
                    ),
                    None => {
                        println!("  ERR 暂存目录里找不到 {}", spec.exe_name);
                        let mut names = Vec::new();
                        if let Ok(rd) = std::fs::read_dir(&stage) {
                            for e in rd.flatten() {
                                names.push(e.file_name().to_string_lossy().into_owned());
                            }
                        }
                        println!("  stage 顶层: {:?}", &names[..names.len().min(12)]);
                    }
                }
            }
            Err(e) => println!("  ERR {} (structural={})", e.msg, e.structural),
        }
        let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn downloads_use_requested_net_mode() {
        // 进程内客户端：Direct = 无代理，Proxy = 指定地址（等价于 curl 的
        // --noproxy * / --proxy），且不受残留代理环境变量影响。
        set_net_override(NetOverride::Direct);
        assert_eq!(current_proxy(), None);

        set_net_override(NetOverride::Proxy("http://127.0.0.1:7890".to_string()));
        assert_eq!(current_proxy().as_deref(), Some("http://127.0.0.1:7890"));
        set_net_override(NetOverride::Auto);
    }

    #[test]
    fn proxy_port_open_parses_common_forms() {
        // 只验证解析规则：写一个临时本地 TCP listener，确认带 userinfo 的 URL
        // 也能取到真正的 host/port。端口 0 与畸形 URL 必须判死。
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://user:pass@127.0.0.1:{port}");
        assert!(proxy_port_open(&url), "解析 userinfo 失败: {url}");
        assert!(!proxy_port_open("http://127.0.0.1:0"));
        assert!(!proxy_port_open("garbage://"));
    }

    #[test]
    fn html_exe_fields_not_swapped() {
        let html = r#"<a href="/q/q/releases/download/v1/tui-project-manager.exe">x</a>"#;
        let a = exe_asset_from_html(html, "q/q", "v1").unwrap();
        assert!(a.url.starts_with("https://github.com/") && a.url.ends_with(".exe"), "url 字段必须是可请求的完整直链，实际 {}", a.url);
        assert!(!a.url.contains(' '), "url 字段不得是文件名");
        // name 要能直接当文件名落盘：不得含分隔符 / 盘符冒号。
        for bad in ['/', '\\', ':', '?', '*', '?', '"', '<', '>', '|'] {
            assert!(!a.name.contains(bad), "name 字段含路径分隔符 {bad:?}：{}", a.name);
        }
        assert!(a.name.ends_with(".exe") && !a.name.contains("github.com"));
        // 候选链必须包含原始直链，且镜像链都以前缀+原始直链组成。
        let chained = candidate_chains(&a.url, false);
        assert!(chained.iter().any(|c| c.url == a.url), "必须保留原始直链");
        assert!(chained.iter().all(|c| c.url.ends_with(&a.url) || c.url == a.url));
    }

    #[test]
    fn html_wrong_tag_ignored() {
        let html = r#"<a href="/q/q/releases/download/vother/Other.exe">x</a>"#;
        assert!(
            exe_asset_from_html(html, "q/q", "v2025.06.30.0001").is_none(),
            "tag 不匹配的资产不得被收下"
        );
    }

    #[test]
    fn html_other_repo_ignored() {
        let html = r#"<a href="/a/b/releases/download/v1/x.exe">x</a>"#;
        assert!(assets_from_html(html, "c/d", "v1").is_empty(), "别的仓库的资产不得混入");
    }

    #[test]
    fn html_query_stripped() {
        let html = r#"<a href="/q/q/releases/download/v1/TUIProjectManager.exe?download=1">x</a>"#;
        let a = exe_asset_from_html(html, "q/q", "v1").unwrap();
        assert_eq!(a.name, "TUIProjectManager.exe");
        assert!(!a.url.contains('?'));
    }

    #[test]
    fn html_no_exe_returns_none() {
        assert!(exe_asset_from_html("<html>nothing</html>", "q/q", "v1").is_none());
    }

    #[test]
    fn looks_like_exe_checks_mz_header() {
        let dir = std::env::temp_dir();
        let p = dir.join("tpm_test_mz_check.bin");
        // 真实 exe ≥256KB 才过体积门（volume gate 2026-09 后加的，旧 6 字节桩恒败）；
        // 构造带 DOS 头（0x3C 处 e_lfanew=0x40）→ "PE\0\0" 的合法最小夹具。
        let mut ok = vec![0u8; 256 * 1024 + 8];
        ok[0..2].copy_from_slice(b"MZ");
        ok[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        ok[0x40..0x44].copy_from_slice(b"PE\0\0");
        std::fs::write(&p, &ok).unwrap();
        assert!(super::looks_like_exe(&p));
        // 同体积但纯 HTML：不判 exe。
        std::fs::write(&p, vec![b'<'; 256 * 1024]).unwrap();
        assert!(!super::looks_like_exe(&p));
        // 体积不够（历史 6 字节桩场景）恒判否。
        std::fs::write(&p, b"MZ\x90\x00\x03\x00").unwrap();
        assert!(!super::looks_like_exe(&p));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn looks_like_zip_checks_magic_and_tail() {
        let p = std::env::temp_dir().join("tpm_test_zip_check.zip");
        // 合法最小桩：头 "PK\x03\x04"、尾 "PK\x05\x06"、体积过 1MB 门。
        let mut ok = vec![0u8; 1024 * 1024 + 16];
        ok[0..4].copy_from_slice(b"PK\x03\x04");
        let n = ok.len();
        ok[n - 4..].copy_from_slice(b"PK\x05\x06");
        std::fs::write(&p, &ok).unwrap();
        assert!(super::looks_like_zip(&p));
        // 截断包：头在、尾缺（镜像断流/代理改写的典型形态）→ 判否。
        let mut truncated = ok.clone();
        let n = truncated.len();
        truncated[n - 4..].fill(0);
        std::fs::write(&p, &truncated).unwrap();
        assert!(!super::looks_like_zip(&p));
        // 错误页 HTML：头不对 → 判否。
        std::fs::write(&p, vec![b'<'; 1024 * 1024 + 16]).unwrap();
        assert!(!super::looks_like_zip(&p));
        // 体积不够（小体积资产/空包）→ 判否。
        std::fs::write(&p, b"PK\x03\x04PK\x05\x06").unwrap();
        assert!(!super::looks_like_zip(&p));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn version_token_from_cli_output() {
        // pi --version / opencode --version 的实际形态
        assert_eq!(parse_version_token("0.87.1\n"), "0.87.1");
        assert_eq!(parse_version_token("1.18.32"), "1.18.32");
        // 带 v 前缀 / 前后杂音
        assert_eq!(parse_version_token("v0.88.0"), "0.88.0");
        assert_eq!(parse_version_token("pi version 0.87.1 (windows-x64)"), "0.87.1");
        // 非版本 token 不能误认（opencode 的资产名 windows-x64 之类）
        assert_eq!(parse_version_token("opencode-windows-x64"), "");
        assert_eq!(parse_version_token(""), "");
    }

    #[test]
    fn tool_versions_compare_by_dotted_numbers() {
        // pi: 0.87.1 → 0.88.0；opencode: 1.18.32 → 1.19.0
        assert!(version_newer("0.88.0", "0.87.1"));
        assert!(version_newer("1.19.0", "1.18.32"));
        assert!(!version_newer("0.87.1", "0.87.1"));
        assert!(!version_newer("0.87.1", "0.88.0"));
    }

    /// 工具 exe 查找顺序：传入的目录（默认 = 本软件所在目录）优先于 PATH，
    /// 且同路径去重。
    #[test]
    fn tool_exe_candidates_prefer_app_dir() {
        let app = PathBuf::from(r"D:\soft\TUIProjectManager");
        let path = std::ffi::OsString::from(r"D:\Agent;D:\Agent\pi");
        let c = tool_exe_candidates("pi.exe", "pi", &[app.clone()], Some(path.clone()));
        assert_eq!(c[0], app.join("pi.exe"));
        assert_eq!(c[1], app.join("pi").join("pi.exe"));
        assert_eq!(c[2], PathBuf::from(r"D:\Agent\pi.exe"));
        assert_eq!(c[3], PathBuf::from(r"D:\Agent\pi\pi.exe"));
        // 多个目录（软件目录 + 用户配的额外目录）按传入顺序。
        let c2 = tool_exe_candidates(
            "pi.exe",
            "pi",
            &[app.clone(), PathBuf::from(r"D:\Agent\pi")],
            None,
        );
        assert_eq!(c2[2], PathBuf::from(r"D:\Agent\pi\pi.exe"));
        // 同路径去重：额外目录与 PATH 命中同一条 → 只留一份。
        let same = tool_exe_candidates(
            "pi.exe",
            "pi",
            &[PathBuf::from(r"D:\Agent\pi")],
            Some(path),
        );
        assert_eq!(
            same,
            vec![
                PathBuf::from(r"D:\Agent\pi\pi.exe"),
                PathBuf::from(r"D:\Agent\pi\pi\pi.exe"),
                PathBuf::from(r"D:\Agent\pi.exe"),
            ]
        );
        // 不给目录也不给 PATH（如 current_exe 失败且关了 PATH）→ 无候选。
        assert!(tool_exe_candidates("pi.exe", "pi", &[], None).is_empty());
    }

    /// 未安装时的新装目录：pi 进 <软件目录>\pi\（zip 含整棵程序树，平铺会把
    /// 软件目录弄脏），opencode 平铺在软件同级目录（zip 只含 exe）。且新装位置
    /// 必须是查找顺序能命中的摆法，否则装完下次检查仍报「未安装」。
    #[test]
    fn fresh_install_dir_keeps_app_dir_clean() {
        let app = PathBuf::from(r"D:\soft\TUIProjectManager");
        let pi = TOOL_SPECS.iter().find(|s| s.id == "pi").unwrap();
        let oc = TOOL_SPECS.iter().find(|s| s.id == "opencode").unwrap();
        assert_eq!(
            tool_fresh_dir_in(&app, pi),
            PathBuf::from(r"D:\soft\TUIProjectManager\pi")
        );
        assert_eq!(tool_fresh_dir_in(&app, oc), app);
        for spec in [pi, oc] {
            let dir = tool_fresh_dir_in(&app, spec);
            let cands = tool_exe_candidates(spec.exe_name, spec.id, &[dir], None);
            assert!(
                cands.iter().any(|c| *c == app.join(spec.id).join(spec.exe_name)),
                "{id}: 新装位置不在查找候选里",
                id = spec.id
            );
        }
    }

    /// 本地版本兜底：`--version` 认不出（或比亲手装的还旧）→ 用装上的 tag，
    /// 免得同一个 tag 反复被报成“有新版本”。认得出且不旧 → 原样用。
    #[test]
    fn local_version_falls_back_to_installed_tag() {
        use super::local_version_with_floor;
        assert_eq!(local_version_with_floor("", Some("0.9.1")), "0.9.1");
        assert_eq!(local_version_with_floor("0.1.0", Some("0.9.1")), "0.9.1");
        assert_eq!(local_version_with_floor("0.9.1", Some("0.9.1")), "0.9.1");
        assert_eq!(local_version_with_floor("1.0.0", Some("0.9.1")), "1.0.0");
        // 没装过（installed=None）就认 --version 的，哪怕它读不出来。
        assert_eq!(local_version_with_floor("", None), "");
    }



    /// 状态栏工具入口的判定：升级优先；已是最新但本软件目录里没有那份时，
    /// 仍给「装到本软件目录」（否则 PATH 里那份会让这台机器一个入口都没有，
    /// 实测就是“pi 在 PATH 上 → 永远不出现安装按钮”）；同级目录不可写时不
    /// 给假入口。
    #[test]
    fn tool_entry_kind_covers_install_fresh() {
        use super::{tool_entry_kind, ToolEntryKind as K};
        // 有新版 → 更新当前所在目录那份
        assert_eq!(tool_entry_kind(true, false, false, true), K::Update);
        assert_eq!(tool_entry_kind(true, true, false, true), K::Update);
        // 完全没装 → 装到本软件目录
        assert_eq!(tool_entry_kind(false, true, false, true), K::InstallFresh);
        // 装在别处（PATH / 别的配置路径），本软件目录里没有 → 也给入口
        assert_eq!(tool_entry_kind(false, false, false, true), K::InstallFresh);
        // 本软件目录里已经有了且无新版 → 不给
        assert_eq!(tool_entry_kind(false, false, true, true), K::None);
        assert_eq!(tool_entry_kind(false, true, true, true), K::InstallFresh);
        // 拿不到本软件目录（current_exe 失败）→ 无处可装，不给假入口
        assert_eq!(tool_entry_kind(false, true, false, false), K::None);
        assert_eq!(tool_entry_kind(false, false, false, false), K::None);
    }

    /// 回归锁：**下载中必须还画得出入口**（否则「✕ 取消」按钮跟着整块消失，
    /// 用户没法取消）。
    /// 本软件同级目录（has_update=false、missing=false、fresh_present=true）
    /// → `tool_entry_kind` 判 None，只按它判就会把更新区收起来。
    #[test]
    fn tool_entry_visible_keeps_entry_during_download() {
        use super::tool_entry_visible;
        // 已装在同级目录、无新版的工具：平时无入口（不占版面）
        assert!(!tool_entry_visible(false, false, false, true, true));
        // 但下载中一定要有——否则取消按钮没处画
        assert!(tool_entry_visible(true, false, false, true, true));
        // 其余情形不受影响
        assert!(tool_entry_visible(false, true, false, true, true));
        assert!(tool_entry_visible(false, false, true, false, true));
        assert!(!tool_entry_visible(false, false, true, false, false));
    }

    /// 自动配置启动命令时挑哪一条顶替：同义（按 tui_command_key）里只挑能**整体
    /// 替换**的；`pi --foo` 这种带参数的替换掉会丢用户参数，只能追加不能顶替。
    #[test]
    fn replaceable_command_picks_whole_entry_only() {
        let f = ClientApp::replaceable_command_idx;
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(f(&list(&["pi --foo"]), "pi"), None);
        assert_eq!(f(&list(&["pi --foo", "pi"]), "pi"), Some(1));
        assert_eq!(f(&list(&[r"D:\old\pi-windows-x64\pi.exe"]), "pi"), Some(0));
        // 带空格的路径整条就是路径，也能整体替换
        assert_eq!(f(&list(&[r"C:\Program Files\pi\pi.exe"]), "pi"), Some(0));
        assert_eq!(f(&list(&[r"C:\Program Files\pi\pi.exe"]), "opencode"), None);
    }

/// 「↺ 自动补齐」与安装完成后的自动写入共用同一套合并规则：幂等（已有可用
    /// 命令不动）、自愈（失效的旧路径就地换成扫到的真路径）、空输入不污染列表。
    #[test]
    fn merge_tui_command_is_idempotent_and_self_healing() {
        use super::MergeHow;
        let f = ClientApp::merge_tui_command;
        let mut list = vec!["nvim".to_string()];
        // 已有的可用命令不动（`NVIM` 与 `nvim` 同义）
        assert_eq!(f(&mut list, r"D:\x\NVIM.exe", |_| true), MergeHow::Kept);
        assert_eq!(list, vec!["nvim".to_string()]);
        // 没有 → 追加
        assert_eq!(f(&mut list, r"D:\Agent\pi\pi.exe", |_| true), MergeHow::Added);
        // 已有等价但**跑不起来**（旧机器路径已不存在）→ 就地换成扫到的真路径
        let mut stale = vec![r"D:\old\pi-windows-x64\pi.exe".to_string()];
        assert_eq!(f(&mut stale, r"D:\Agent\pi\pi.exe", |_| false), MergeHow::Replaced);
        assert_eq!(stale, vec![r"D:\Agent\pi\pi.exe".to_string()]);
        // 扫到的就是死命令自身 → 也不堆重复项
        assert_eq!(f(&mut stale, r"D:\Agent\pi\pi.exe", |_| false), MergeHow::Replaced);
        assert_eq!(stale.len(), 1);
        // 已有的可用裸名 `pi` 不动
        assert_eq!(f(&mut list, "pi", |_| true), MergeHow::Kept);
        assert_eq!(list, vec!["nvim".to_string(), r"D:\Agent\pi\pi.exe".to_string()]);
        // 再补一次同一路径 → 幂等
        assert_eq!(f(&mut list, r"D:\Agent\pi\pi.exe", |_| true), MergeHow::Kept);
        assert_eq!(list.len(), 2);
        // 带参数的旧命令替换不得（会丢参数）：改不动就追加一条
        let mut args = vec!["pi --foo".to_string()];
        assert_eq!(f(&mut args, r"D:\Agent\pi\pi.exe", |_| false), MergeHow::Added);
        assert_eq!(args.len(), 2);
        // 空输入不污染列表
        let mut list2 = vec!["nvim".to_string()];
        assert_eq!(f(&mut list2, "   ", |_| false), MergeHow::Kept);
        assert_eq!(list2, vec!["nvim".to_string()]);
    }

    #[test]
    fn tool_asset_names_follow_machine_arch() {
        for tpl in TOOL_SPECS.iter().flat_map(|s| s.asset_tpls) {
            let name = tpl.replace("{arch}", win_arch());
            assert!(!name.contains("{arch}"), "架构占位符未替换: {name}");
            assert!(name.ends_with(".zip"), "工具资产应为 zip: {name}");
        }
        // x64 机器上 pi 的真实产物名。
        if win_arch() == "x64" {
            assert_eq!(TOOL_SPECS[0].asset_tpls[0].replace("{arch}", win_arch()), "pi-windows-x64.zip");
            assert_eq!(
                TOOL_SPECS[1].asset_tpls[0].replace("{arch}", win_arch()),
                "opencode-windows-x64.zip"
            );
        }
    }

    #[test]
    fn html_zip_asset_extracted() {
        // 工具 release 的 zip 资产也走同一个 HTML 解析器（expanded_assets 片段）
        let html = r#"<a href="/earendil-works/pi/releases/download/v0.88.0/pi-windows-x64.zip">pi</a>"#;
        let all = assets_from_html(html, "earendil-works/pi", "v0.88.0");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, "pi-windows-x64.zip");
        assert_eq!(
            all[0].1,
            "https://github.com/earendil-works/pi/releases/download/v0.88.0/pi-windows-x64.zip"
        );
        // tag 不匹配 / 无资产
        assert!(assets_from_html(html, "earendil-works/pi", "v0.87.1").is_empty());
        assert!(assets_from_html("<html>nothing</html>", "earendil-works/pi", "v1").is_empty());
    }

    #[test]
    fn expanded_assets_fragment_parsed() {
        // expanded_assets 片段里链接带 <a href> + 换行/引号收尾，属性顺序也不定，
        // 解析必须只认路径本身，别把 host/tag 对错仓库的收进来。
        let html = r#"
            <li><a href="/anomalyco/opencode/releases/download/v1.2.3/opencode-windows-x64.zip" data-view-component="true">opencode-windows-x64.zip</a></li>
            <li><a href="/anomalyco/opencode/releases/download/v1.2.3/opencode-linux-x64.zip">linux</a></li>
        "#;
        let all = assets_from_html(html, "anomalyco/opencode", "v1.2.3");
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|(_, u)| u.contains("/anomalyco/opencode/")));
        assert!(all[0].1.ends_with("/opencode-windows-x64.zip"));
    }

    #[test]
    fn asset_table_from_json_reads_size_and_url() {
        let j = r#"{"assets":[
            {"name":"opencode-windows-x64.zip","browser_download_url":"https://github.com/anomalyco/opencode/releases/download/v1.2.3/opencode-windows-x64.zip","size":65000000},
            {"name":"checksums.txt","browser_download_url":"https://x/checksums.txt","size":10}
        ]}"#;
        let v: serde_json::Value = serde_json::from_str(j).unwrap();
        let t = asset_table_from_json(&v).unwrap();
        assert_eq!(t["opencode-windows-x64.zip"].1, 65_000_000);
        // 空表当失败：否则「这版没有资产」会被当成拿到了表，后面一步也不走
        assert!(asset_table_from_json(&serde_json::json!({"assets":[]})).is_err());
    }

    #[test]
    fn pick_tool_assets_exact_first_then_discovery() {
        let names = vec!["opencode-windows-x64.zip".to_string()];
        let mut t: AssetTable = AssetTable::new();
        for n in [
            "opencode-windows-x64.zip",
            "opencode-windows-x64-baseline.zip",
            "opencode-linux-x64.zip",
            "opencode-windows-arm64.zip",
            "checksums.txt",
            "source.zip",
        ] {
            t.insert(n.into(), (format!("https://u/{n}"), 1));
        }
        let got: Vec<String> = pick_tool_assets(&t, &names)
            .into_iter()
            .map(|(n, _, _)| n)
            .collect();
        // 模板精确命中第一；发现项按「普通版 → 兼容版」排；别的架构/校验文件不进
        assert_eq!(
            got,
            vec![
                "opencode-windows-x64.zip",
                "opencode-windows-x64-baseline.zip"
            ]
        );
    }

    #[test]
    fn pick_tool_assets_survives_renamed_product() {
        // 上游改名（pi-windows-x64-gnu.zip）时仍能发现并下载，不至于全线 404。
        let names = vec!["pi-windows-x64.zip".to_string()];
        let mut t: AssetTable = AssetTable::new();
        t.insert("pi-windows-x64-gnu.zip".into(), ("https://u/gnu".into(), 42));
        let got = pick_tool_assets(&t, &names);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "pi-windows-x64-gnu.zip");
        assert_eq!(got[0].2, 42, "字节数要带出来，进度才有百分比");
    }

    /// 回归：tag 探查源里**不得**再出现 jsDelivr。
    /// 事故二（与 jsDelivr 同形、换了个马甲）：**tag 探查的 HTML 源咬到了
    /// GitHub 页面里的路由元数据**。
    ///
    /// `tag_probes` 里的 `PS HTML` 源把整页正文交给 `parse_tag`，而旧实现是
    /// `body.find("/releases/tag/")` 取**第一个**。GitHub 是 React 页，`<head>`
    /// 里这行排在真 tag 链接**前面**：
    ///
    /// ```html
    /// <meta name="route-pattern" content="/:user_id/:repository/releases/tag/*name">
    /// ```
    ///
    /// 于是抠出来的是 `/*name" data-turbo-transient>`：非空、能过「返回空 tag」
    /// 检查、curl 直连 8s 就能连通还常常抢在镜像前面 → 状态栏冒出一个鬼版本号，
    /// 点下去拼出的 `…/releases/download/*name"…/opencode-windows-x64.zip` 全 404。
    /// 现象与 jsDelivr 那次一模一样（异常版本号 + 下载必失败），但根因在解析器。
    ///
    /// 真实标签页正文里 13 处 `/releases/tag/` 依次是：`*name`（模板，1 处）、
    /// `v1.18.33`（真 tag，6 处）、`v1.18.33&quot;,…`（内嵌 JSON，被 `;` 截断后
    /// 仍不合法）。只有第 2 类能过闸——下面把现场存成夹具钉住。
    #[test]
    fn parse_tag_skips_route_pattern_meta_in_release_page() {
        // GitHub 标签页正文骨架（按真实顺序：route-pattern 在 <title>/真链接之前）
        let page = concat!(
            r#"<meta name="route-pattern" content="/:user_id/:repository/releases/tag/*name">"#,
            "<title>Release v1.18.33 - anomalyco/opencode - GitHub</title>",
            r#"<a href="/anomalyco/opencode/releases/tag/v1.18.33">v1.18.33</a>"#,
            r#"<a href="/anomalyco/opencode/releases/tag/v1.18.33&quot;,&quot;user_id&quot;:null}}"#,
        );
        let p = Probe::new("GitHub HTML", String::new(), ProbeKind::HtmlTag, 8, 15);
        assert_eq!(parse_tag(&p, page).unwrap(), "v1.18.33");

        // 旧实现的形状：只认第一个 → 必须换掉（这条断言就是本次回归的根因）
        let naive = &page[page.find("/releases/tag/").unwrap() + "/releases/tag/".len()..];
        assert!(
            !is_plausible_tag(naive.trim()),
            "第一个 /releases/tag/ 仍是路由模板碎片，不能直接当 tag 用：{naive:?}"
        );

        // curl 的 HtmlTag 源给的是重定向 URL（整段就一个链接）→ 照旧能用
        let red = "https://github.com/anomalyco/opencode/releases/tag/v1.18.33";
        assert_eq!(parse_tag(&p, red).unwrap(), "v1.18.33");

        // 一个合法 tag 都找不到（错误页 / 只有模板）→ 判失败让这一源退场，
        // 绝不能把 HTML 碎片当 tag 放行进下载链
        let err_page = "<html><body>503 Service Unavailable</body></html>";
        assert!(parse_tag(&p, err_page).is_err(), "错误页不该解析出 tag");
        let only_meta =
            r#"<meta name="route-pattern" content="/:user_id/:repository/releases/tag/*name">"#;
        assert!(parse_tag(&p, only_meta).is_err(), "只有路由模板时必须判失败");
    }

    /// tag 合法性闸：拒掉 HTML 碎片 / 路径 / 带引号的一坨，放行正常 tag。
    /// 这道闸对 JSON 源同样生效——历史上就混进过一个返回 npm 包版本的源。
    #[test]
    fn is_plausible_tag_rejects_html_fragments() {
        for ok in ["v1.18.33", "1.18.33", "v0.99.1", "1.0.0-rc.1", "v2.0.20"] {
            assert!(is_plausible_tag(ok), "{ok} 应当合法");
        }
        for bad in [
            r#"/*name" data-turbo-transient"#,
            "*name",
            "",
            "v1.18.33&quot;,&quot;user_id&quot;:null",
            "../../evil",
            "v1 18 33",
            "1.18.33\nX-Injected: 1",
        ] {
            assert!(!is_plausible_tag(bad), "{bad:?} 应当判非法");
        }
    }

    /// 事故：`data.jsdelivr.com/v1/packages/gh/{repo}` 返回的是仓库发布到 npm 的
    /// 包版本，不是 GitHub Release 的 tag。opencode 的 npm 版是 `2.0.20`（Release
    /// tag 是 `v1.18.33`），`.../releases/download/2.0.20/…` 必然 404，且
    /// `version_newer("2.0.20", "1.18.32")` 为真 → 装完也永远显示「有新版本」。
    /// jsDelivr 又是抢跑极快的 CDN，排前面就总是它先赢，其余源没机会纠正。
    #[test]
    fn tag_probes_exclude_npm_version_sources() {
        let urls: Vec<String> = tag_probes("anomalyco/opencode").into_iter().map(|p| p.url).collect();
        assert!(
            !urls.iter().any(|u| u.contains("jsdelivr")),
            "tag 探查源里不能有 jsDelivr：npm 包版本 ≠ Release tag\n{urls:?}"
        );
// 兜底：剩下的源都得是「以 GitHub Release 为准」的
        assert!(
            urls.iter().all(|u| u.contains("github.com")),
            "tag 探查只应走 GitHub 系源\n{urls:?}"
        );
    }

    /// 事故回归：下载/探查都不能再「一源一线程全部并发」——并发扇出会撞
    /// api.github.com 匿名限流、把带宽平分到每条都跌破速度地板，于是整轮
    /// 「所有下载源下载失败」。钉住两件事：
    ///  1. 探查源表里 GH_MIRRORS 的那些条目标了 pool（预算可跳过），直连与
    ///     curl 直连保底一条都不能标（它必须试到底）；
    ///  2. 候选链铺开仍是「镜像池在前、保底在后」的顺序。
    #[test]
    fn probe_and_download_sources_are_sequential_pool_then_backup() {
        let probes = tag_probes("anomalyco/opencode");
        let pool: Vec<&str> = probes.iter().filter(|p| p.pool).map(|p| p.desc.as_str()).collect();
        assert_eq!(
            pool.len(),
            GH_MIRRORS.len(),
            "tag 源表里的镜像条数应与 GH_MIRRORS 一一对应\n{pool:?}"
        );
        assert!(
            probes.iter().any(|p| !p.pool && p.url.starts_with("https://api.github.com/")),
            "GitHub API 直连必须是非池源（预算不能砍掉它）"
        );
        let direct_url = "https://github.com/o/r/releases/download/v1/x.zip";
        let chains_direct = candidate_chains(direct_url, false);
        assert_eq!(chains_direct.first().map(|c| c.pool), Some(false), "直连优先时首条必须是直链");
        assert_eq!(chains_direct.first().map(|c| c.url.as_str()), Some(direct_url));
        let chains_mirror = candidate_chains(direct_url, true);
        let first_direct = chains_mirror.iter().position(|c| !c.pool).expect("必须有直连保底链");
        assert!(chains_mirror[..first_direct].iter().all(|c| c.pool), "镜像优先时镜像必须排在直连前面");
        assert_eq!(chains_mirror[first_direct].url, direct_url);
        assert!(chains_mirror.iter().all(|c| c.url.ends_with("x.zip")), "候选链 URL 必须以资产直链结尾\n{chains_mirror:?}");
    }

    #[test]
    fn parse_release_list_keeps_order_and_skips_draft_prerelease() {
        let body = serde_json::json!([
            {
                "tag_name": "v1.18.33",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {"name": "opencode-windows-x64.zip",
                     "browser_download_url": "https://u/x64.zip", "size": 62127126},
                    {"name": "opencode-linux-x64.tar.gz",
                     "browser_download_url": "https://u/l.tgz", "size": 60}
                ]
            },
            {"tag_name": "v2.0.0-rc1", "draft": false, "prerelease": true,
             "assets": [{"name": "opencode-windows-x64.zip",
                         "browser_download_url": "https://u/rc.zip", "size": 1}]},
            {"tag_name": "v1.18.32", "draft": false, "prerelease": false,
             "assets": [{"name": "opencode-windows-x64.zip",
                         "browser_download_url": "https://u/old.zip", "size": 62}]}
        ]);
        let got = parse_release_list(&body.to_string()).unwrap();
        let tags: Vec<&str> = got.iter().map(|(t, _)| t.as_str()).collect();
        // 预发布不进候选；新 → 旧的原序必须保留（不自己比版本号）
        assert_eq!(tags, vec!["v1.18.33", "v1.18.32"]);
        assert_eq!(got[0].1["opencode-windows-x64.zip"].1, 62127126, "字节数要带出来");
        assert!(parse_release_list("[]").is_err(), "空列表当失败");
        assert!(parse_release_list("not json").is_err());
    }

    /// 回归：错 tag 会被发布列表换成「真的带产物」的那个。
    ///
    /// 事故现场就是 tag=`2.0.20`（npm 版）打不进 opencode 的 release；这里用
    /// 纯函数钉住「只要列表里有带 Windows 压缩包的 release，就该选最新的它」。
    #[test]
    fn pick_release_tag_anchors_on_assets_not_probe() {
        let mk = |tag: &str, with_zip: bool| -> ReleaseEntry {
            let mut t: AssetTable = AssetTable::new();
            if with_zip {
                t.insert(
                    "opencode-windows-x64.zip".into(),
                    ("https://u/x64.zip".into(), 62),
                );
            } else {
                t.insert("opencode-linux-x64.tar.gz".into(), ("https://u/l.tgz".into(), 60));
            }
            (tag.to_string(), t)
        };
        let names = vec!["opencode-windows-x64.zip".to_string()];
        // 最新那个没发 Windows 包 → 往下一个找，而不是直接用最新
        let rel = vec![mk("v1.18.33", false), mk("v1.18.32", true), mk("v1.18.31", true)];
        assert_eq!(
            pick_release_tag_with_assets(&rel, &names).as_deref(),
            Some("v1.18.32")
        );
        // 全都没有 → None（交给上层报「上游改了产物名」）
        let rel = vec![mk("v1.18.33", false), mk("v1.18.32", false)];
        assert_eq!(pick_release_tag_with_assets(&rel, &names), None);
        // 空列表不 panic
        assert_eq!(pick_release_tag_with_assets(&[], &names), None);
    }

    /// 错 tag 自愈后，完成文案用的 tag 必须是**实际下载**的那个，不能是探查来的
    /// 错 tag（否则装的是 1.18.33、状态栏却报 2.0.20，下次又判「有新版本」）。
    #[test]
    fn corrected_tag_is_not_compared_as_version() {
        // 装好 1.18.33 后，探查若仍报 npm 版 2.0.20，必须认为「无新版本」。
        assert!(!version_newer("1.18.33", "2.0.20"));
    }

    #[test]
    fn shard_fp_separates_tags_and_assets() {
        // 同一工具的不同 tag / 不同资产名必须落在不同分片上，否则 -C - 续传
        // 会把两个不同的包首尾拼起来。
        let a = shard_fp("v1.2.3/opencode-windows-x64.zip");
        let b = shard_fp("v1.2.3/opencode-windows-x64-baseline.zip");
        let c = shard_fp("v1.2.4/opencode-windows-x64.zip");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, shard_fp("v1.2.3/opencode-windows-x64.zip"), "指纹要稳定");
        assert_eq!(a.len(), 8);
    }

    #[test]
    fn purge_other_shards_keeps_current() {
        let dir = std::env::temp_dir().join("tpm_test_shards");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keep = shard_fp("v2/pi-windows-x64.zip");
        std::fs::write(dir.join(format!(".pi-update.zip.{keep}.c0.new")), b"keep").unwrap();
        std::fs::write(dir.join(format!(".pi-update.zip.{keep}.new")), b"done").unwrap();
        std::fs::write(dir.join(".pi-update.zip.deadbeef.c0.new"), b"old").unwrap();
        std::fs::write(dir.join("other-tool.zip.c0.new"), b"unrelated").unwrap();
        let n = purge_other_shards(&dir, ".pi-update.zip", &keep);
        assert_eq!(n, 1);
        assert!(dir.join(format!(".pi-update.zip.{keep}.c0.new")).exists());
        assert!(dir.join(format!(".pi-update.zip.{keep}.new")).exists());
        assert!(!dir.join(".pi-update.zip.deadbeef.c0.new").exists());
        // 别的工具的分片不许被牵连
        assert!(dir.join("other-tool.zip.c0.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_exe_in_stage_handles_wrapper_dir() {
        let dir = std::env::temp_dir().join("tpm_test_stage_find");
        let _ = std::fs::remove_dir_all(&dir);
        let stage = dir.join("stage");
        std::fs::create_dir_all(stage.join("pi-windows-x64/assets")).unwrap();
        // 套了一层同名目录（发布方常见做法）：原实现只认 stage/pi.exe，
        // 认不到就从「包结构不符」一路重下 5 次 44MB。
        std::fs::write(stage.join("pi-windows-x64/pi.exe"), b"MZ").unwrap();
        assert_eq!(
            find_exe_in_stage(&stage, "pi.exe"),
            Some(stage.join("pi-windows-x64/pi.exe"))
        );
        // 平铺（无套壳）也要认得
        std::fs::write(stage.join("pi.exe"), b"MZ").unwrap();
        assert_eq!(find_exe_in_stage(&stage, "pi.exe"), Some(stage.join("pi.exe")));
        // 确实没有 → None（上层据此判定包结构不符，停止重试）
        assert_eq!(find_exe_in_stage(&dir.join("empty"), "pi.exe"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_err_classifies_structural() {
        // 结构性失败不该再触发「换源重下 60MB」
        let e = ToolErr::structural("包结构与预期不符");
        assert!(e.structural);
        assert!(!ToolErr::net("连接超时").structural);
        // From<String> 默认按网络类处理（保守：宁可多重下一次）
        let e: ToolErr = "下载失败".to_string().into();
        assert!(!e.structural);
    }

    #[test]
    fn staged_exe_reuse_detected_and_consumed() {
        // 「被占用」后重试时应复用暂存里已解好的 exe，而不是重下 60MB 包。
        let dir = std::env::temp_dir().join("tpm_test_reuse");
        let _ = std::fs::remove_dir_all(&dir);
        let stage = dir.join(".pi-update-stage");
        std::fs::create_dir_all(&stage).unwrap();
        // 有效 exe（DOS 头 + PE 签名 + 过体积门）→ 可复用
        let mut pe = vec![0u8; 256 * 1024 + 8];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        std::fs::write(stage.join("pi.exe"), &pe).unwrap();
        assert!(stage.join("pi.exe").is_file() && super::looks_like_exe(&stage.join("pi.exe")));
        // 残留的坏文件不得被复用（否则会拿损坏产物去替换正式名）
        std::fs::write(stage.join("bad.exe"), b"not an exe").unwrap();
        assert!(!(stage.join("bad.exe").is_file() && super::looks_like_exe(&stage.join("bad.exe"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_update_rejects_bad_exe_keeps_final() {
        // 工具链复用 install_update：替换前仍会做 PE 头校验，坏产物不得换上。
        let dir = std::env::temp_dir().join("tpm_test_install");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let newf = dir.join("pi.exe.new");
        let finalp = dir.join("pi.exe");
        let oldp = dir.join("pi.exe.old");
        std::fs::write(&newf, b"not a pe file").unwrap();
        std::fs::write(&finalp, b"old").unwrap();
        let msgs = std::sync::Mutex::new(Vec::new());
        let got = super::install_update(&newf, &finalp, &oldp, &|m| {
            msgs.lock().unwrap().push(m.to_string())
        });
        let msgs = msgs.into_inner().unwrap();
        assert!(matches!(got, super::InstallOutcome::BadDownload));
        // 正式名保持原样，坏产物已被删（避免被 -C - 续传拼坏）
        assert_eq!(std::fs::read(&finalp).unwrap(), b"old");
        assert!(!newf.exists());
        // 提示不能含「失败」字样：自更新 UI 按该关键字复位 downloading 状态
        assert!(msgs.iter().all(|m| !m.contains("失败")), "{msgs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_zip_roundtrip() {
        // 用系统 bsdtar 打个真 zip，再解出来验证解压链路（含暂存目录清理）。
        let dir = std::env::temp_dir().join("tpm_test_extract");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("t.zip");
        std::fs::write(dir.join("hello.txt"), b"hello zip").unwrap();
        let mut cmd = std::process::Command::new(tar_bin());
        cmd.arg("-a").arg("-cf").arg(&zip).arg("-C").arg(&dir).arg("hello.txt");
        assert!(cmd.output().unwrap().status.success(), "bsdtar 打 zip 应成功");
        let dest = dir.join("out");
        extract_zip(&zip, &dest).expect("解压应成功");
        assert_eq!(
            std::fs::read_to_string(dest.join("hello.txt")).unwrap(),
            "hello zip"
        );
        // 再解一次：暂存目录应先被清空（不留上一次的残留）
        std::fs::write(dest.join("stale.txt"), b"x").unwrap();
        extract_zip(&zip, &dest).expect("二次解压应成功");
        assert!(!dest.join("stale.txt").exists(), "暂存目录应先清空");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_tree_copies_all_but_exe_and_keeps_extra() {
        let dir = std::env::temp_dir().join("tpm_test_sync");
        let _ = std::fs::remove_dir_all(&dir);
        let stage = dir.join("stage");
        let inst = dir.join("inst");
        std::fs::create_dir_all(stage.join("native/win32")).unwrap();
        std::fs::create_dir_all(inst.join("node_modules")).unwrap();
        std::fs::write(stage.join("pi.exe"), b"MZ").unwrap();
        std::fs::write(stage.join("package.json"), b"{}").unwrap();
        std::fs::write(stage.join("native/win32/a.node"), b"node").unwrap();
        // 安装目录里已有同名文件（要覆盖）与自装目录（不能删）
        std::fs::write(inst.join("package.json"), b"old").unwrap();
        std::fs::write(inst.join("node_modules/keep.txt"), b"keep").unwrap();
        let fails = sync_tree(&stage, &inst, "pi.exe");
        assert_eq!(fails, 0);
        assert_eq!(std::fs::read_to_string(inst.join("package.json")).unwrap(), "{}");
        assert_eq!(
            std::fs::read_to_string(inst.join("native/win32/a.node")).unwrap(),
            "node"
        );
        // 主 exe 由 install_update 负责，sync_tree 不碰
        assert!(!inst.join("pi.exe").exists());
        // 用户自装内容保留
        assert!(inst.join("node_modules/keep.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 替换链路（install_update）的真机验证。`cargo test -- --ignored live_install_ --nocapture`
///
/// 为什么必须真机：`install_update` 的每条分支都踩 Windows 的文件语义，而单测里
/// 一个都造不出来——
///  - **运行映像禁止覆盖写、却允许 rename**（unlock_exe 能腾出正式名全靠这条），
///    std 的 `File::open` 句柄（带 FILE_SHARE_DELETE）模拟不出来，只能真起一个进程；
///  - **独占句柄挡住 rename 源**（Defender 扫 .new 的等效场景），只能用
///    `share_mode(0)` 真锁；
///  - **回滚要 20s 重试窗口耗尽才触发**，也造不出来。
/// 沙箱全在 target/live_install/ 下，不碰真实安装目录；唯一例外是
/// `live_install_into_real_path`，需显式给环境变量才动真文件（见该用例）。
#[cfg(all(test, windows))]
mod live_install_tests {
    use super::{install_update, looks_like_exe, InstallOutcome};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// 每例一个独立沙箱（跑之前清空，避免上一轮的残留把结论带偏）。
    fn sandbox(name: &str) -> PathBuf {
        let root = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_owned()))
            .unwrap_or_else(std::env::temp_dir)
            .join("live_install");
        let dir = root.join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 「刚下载好的 .new」夹具：测试二进制自身就是一枚 10MB+ 的合法 exe（MZ+PE
    /// 头齐全），不必造假字节——体积门、e_lfanew 对齐这些只有真产物才有意义。
    /// 文件名照生产格式 `{资产名}.{指纹}.new`，顺手验证指纹路径没被写坏。
    fn fresh_new(dir: &Path, fp: &str) -> PathBuf {
        let dst = dir.join(format!("tui-project-manager.exe.{fp}.new"));
        std::fs::copy(std::env::current_exe().unwrap(), &dst).unwrap();
        dst
    }

    /// 内容指纹（fnv1a）：只用于「是不是同一个文件」的相等判断，不做安全用途。
    fn fnv(p: &Path) -> String {
        use std::io::Read;
        let mut f = std::fs::File::open(p).unwrap();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            for b in &buf[..n] {
                h ^= *b as u64;
                h = h.wrapping_mul(0x1000_0000_01b3);
            }
        }
        format!("{h:016x}（{} 字节）", std::fs::metadata(p).unwrap().len())
    }

    /// 收集 sink 消息（生产里是状态栏通道），断言文案与实际分支对得上。
    struct Msgs(Mutex<Vec<String>>);
    impl Msgs {
        fn new() -> Self {
            Msgs(Mutex::new(Vec::new()))
        }
        fn push(&self, m: &str) {
            println!("  状态栏: {m}");
            self.0.lock().unwrap().push(m.to_owned());
        }
        fn joined(&self) -> String {
            self.0.lock().unwrap().join(" | ")
        }
    }

    /// 把沙箱里那枚 exe 变成「另一个正在运行的实例」：ping 的副本 + `-t` 长跑。
    /// 这样正式名就是一个真·运行映像，覆盖写必被拒、rename 却允许——与生产里
    /// 「用户手滑开了第二个实例」的情形同构。
    fn spawn_running_instance(exe: &Path) -> std::process::Child {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(exe);
        c.args(["-t", "127.0.0.1"]);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW，测试别往桌面弹黑窗
        let child = c.spawn().expect("起「另一个实例」失败");
        std::thread::sleep(std::time::Duration::from_millis(600)); // 等映像映射完成
        child
    }

    /// 快路径：正式名空闲 → 一次 rename 就装上（自更新最常见的分支）。
    #[test]
    #[ignore = "要真动文件，手动跑"]
    fn live_install_fast_path() {
        let dir = sandbox("fast_path");
        let final_path = dir.join("tui-project-manager.exe");
        let old_path = dir.join("tui-project-manager.exe.old");
        let new_file = fresh_new(&dir, "fastpath");
        std::fs::copy(std::env::current_exe().unwrap(), &final_path).unwrap();
        let new_fp = fnv(&new_file);

        let msgs = Msgs::new();
        let outcome = install_update(&new_file, &final_path, &old_path, &|m| msgs.push(m));

        assert!(matches!(outcome, InstallOutcome::Done), "快路径应装上");
        assert_eq!(fnv(&final_path), new_fp, "正式名必须是新版本");
        assert!(!new_file.exists(), ".new 应被 rename 走，不留残骸");
        println!("正式名 = {}", fnv(&final_path));
    }

    /// 慢路径：正式名是**另一个正在运行的实例**。真机实测（Windows 11）：覆盖写 /
    /// 覆盖 rename 打在运行映像上是 os error 5「拒绝访问」且**永不**释放，但把运行
    /// 映像 rename 走是放行的 → 腾名 → 放入 .new。这条分支以前只在注释里被论证过，
    /// 从没在真机上跑通过。
    ///
    /// 别断言「正在挪开旧版本」这类进度文案：它只在 rename **失败、等系统释放**时
    /// 才发（report_every），慢路径一次成功时是静默的。走没走慢路径的真指纹是
    /// `.old` 里躺着旧映像的字节。
    #[test]
    #[ignore = "要真动文件 + 起子进程，手动跑"]
    fn live_install_slow_path_when_final_is_running_image() {
        let dir = sandbox("slow_path");
        let final_path = dir.join("tui-project-manager.exe");
        let old_path = dir.join("tui-project-manager.exe.old");
        let new_file = fresh_new(&dir, "slowpath");
        // 正式名 = ping 的副本并真的跑起来。不用真实应用 exe：那 14MB 的东西会
        // 带出窗口/子进程把沙箱搅浑，而这里要的只是「运行映像」这一个文件语义。
        std::fs::copy(r"C:\Windows\System32\ping.exe", &final_path).unwrap();
        // 生产流程（start_download）会先把正式名 copy 成 .old。这里放一份**陈旧**
        // .old：慢路径必须先清掉它，否则 rename 目标被占、白耗 8s 窗口。
        std::fs::write(&old_path, b"stale backup from last time").unwrap();
        let old_fp = fnv(&final_path);
        let new_fp = fnv(&new_file);
        let mut child = spawn_running_instance(&final_path);

        let msgs = Msgs::new();
        let outcome = install_update(&new_file, &final_path, &old_path, &|m| msgs.push(m));
        let _ = child.kill();
        let _ = child.wait();

        assert!(matches!(outcome, InstallOutcome::Done), "慢路径也应装上");
        assert_eq!(fnv(&final_path), new_fp, "腾出的正式名要放新版本");
        assert_eq!(fnv(&old_path), old_fp, "旧映像应完整挪进 .old（兼备份）——这就是慢路径的真指纹");
        assert!(!new_file.exists());
        println!("状态栏: {}", msgs.joined());
    }

    /// 回滚：`.new` 被独占句柄占住（Defender 实时扫描的等效场景）→ 快路径与最后
    /// 一步 rename 全部失败 → 必须把 .old 挪回正式名，绝不能让用户落到
    /// 「正式名没了、只剩 .running」的空档。
    ///
    /// 锁必须在 install_update 跑起来**之后**才拿：step 0 的 looks_like_exe 要
    /// 读 .new，抢在它前面锁会被判成损坏产物（BadDownload），测的就不是回滚了。
    #[test]
    #[ignore = "要真动文件 + 约 35s 重试窗口，手动跑"]
    fn live_install_rolls_back_when_new_file_is_locked() {
        let dir = sandbox("rollback");
        let final_path = dir.join("tui-project-manager.exe");
        let old_path = dir.join("tui-project-manager.exe.old");
        let new_file = fresh_new(&dir, "rollback");
        std::fs::copy(std::env::current_exe().unwrap(), &final_path).unwrap();
        let old_fp = fnv(&final_path);
        let new_fp = fnv(&new_file);

        // 锁形态很讲究：只放行**读**（share_mode = FILE_SHARE_READ），不放行
        // delete/write —— 与杀软扫描句柄同构。真用 share_mode(0)（谁都不许碰）
        // 会把 step 0 的 looks_like_exe 也挡掉，结果判成 BadDownload，测的就不是
        // 回滚了；这条测试要的正是「读得了、改不动」。
        const FILE_SHARE_READ: u32 = 0x1;
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&new_file)
            .expect("按杀软形态打开 .new 失败");
        assert!(looks_like_exe(&new_file), "锁只挡改名，读仍应放行");

        let msgs = Msgs::new();
        let outcome = install_update(&new_file, &final_path, &old_path, &|m| msgs.push(m));
        drop(holder); // 先放锁，再断言

        assert!(
            matches!(outcome, InstallOutcome::Occupied),
            "被占住只能报 Occupied 等用户重试"
        );
        assert_eq!(fnv(&final_path), old_fp, "回滚后正式名必须还是旧版且可用");
        assert_eq!(fnv(&new_file), new_fp, ".new 要保留供稍后重试，不能删");
        let log = msgs.joined();
        assert!(log.contains("已回滚保留旧版本"), "文案应说明已回滚：{log}");
        assert!(log.contains("持续被其他进程占用"), "应点名 .new 被占：{log}");
        println!("回滚后正式名 = {}", fnv(&final_path));
    }

    /// 坏产物：镜像返错误页 / 截断文件 → BadDownload，当场删掉（否则残留会被
    /// 下一轮 `-C -` 续传拼成更坏的 exe），正式名分毫不动。
    #[test]
    #[ignore = "要真动文件，手动跑"]
    fn live_install_rejects_corrupt_new() {
        let dir = sandbox("corrupt");
        let final_path = dir.join("tui-project-manager.exe");
        let old_path = dir.join("tui-project-manager.exe.old");
        std::fs::copy(std::env::current_exe().unwrap(), &final_path).unwrap();
        let old_fp = fnv(&final_path);
        // 体积过得去、头不对：镜像的错误页就是这样（几百 KB 的 HTML）。
        let junk = dir.join("tui-project-manager.exe.corrupt.new");
        std::fs::write(&junk, vec![b'<'; 512 * 1024]).unwrap();

        let msgs = Msgs::new();
        let outcome = install_update(&junk, &final_path, &old_path, &|m| msgs.push(m));

        assert!(matches!(outcome, InstallOutcome::BadDownload));
        assert!(!junk.exists(), "坏产物必须当场删掉，不能被续传拼坏");
        assert_eq!(fnv(&final_path), old_fp, "正式名不受影响");
        assert!(msgs.joined().contains("已自动换源重新下载"));
    }

    /// 端到端：真联网跑生产用的 `download_update`（当前代码里的下载链），把产物
    /// 装进沙箱的正式名。覆盖「tag → 资产直链 → 分片下载 → 校验 → 替换」整条，
    /// 且完全不动真实安装目录。
    #[test]
    #[ignore = "要真联网 + 真动文件，手动跑"]
    fn live_self_update_download_then_install() {
        use super::{download_update, fetch_latest_tag, SELF_REPO};
        let dir = sandbox("e2e");
        println!("--- 1) fetch_latest_tag({SELF_REPO}) ---");
        let tag = fetch_latest_tag(SELF_REPO).expect("取最新 tag 失败");

        println!("--- 2) download_update({tag}) ---");
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let printer = std::thread::spawn(move || {
            let mut last = 0u64;
            while let Ok((done, _total)) = rx.recv() {
                if done / (1 << 20) != last / (1 << 20) {
                    last = done;
                    println!("  进度 {}.{} MB", done >> 20, (done & 0xFF_FFFF) >> 16);
                }
            }
        });
        let new_file = PathBuf::from(download_update(&tag, &dir, tx, &cancel).expect("下载失败"));
        let _ = printer.join().unwrap();

        println!("  产物 = {} → {}", new_file.display(), fnv(&new_file));
        // 留一份产物：真实目录的替换验证（live_install_into_real_path）要拿它当
        // .new，而 install_update 会把 .new rename 走，不留就白下一趟。
        let kept = dir.parent().unwrap().join("downloaded_release.exe");
        std::fs::copy(&new_file, &kept).unwrap();
        println!("  产物留档 = {}", kept.display());
        assert!(looks_like_exe(&new_file), "下载产物必须是合法 exe");
        assert!(
            new_file.to_string_lossy().ends_with(".new"),
            "产物名必须是 .new 续传分片，实际 {}",
            new_file.display()
        );
        // 装反字段的历史坑：url 字段拿到纯文件名、name 字段拿到整条 URL，于是续传
        // 分片名长成「…/https://github.com/….exe.<fp>.c0.new」——带 '/' 与 ':'，
        // Windows 开不出这个文件（curl error 23，分片恒 0 字节 → 进度永远卡 0）。
        // 只查文件名：整条路径本来就带盘符冒号。
        let fname = new_file.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !fname.contains('/') && !fname.contains('\\') && !fname.contains(':'),
            "产物文件名不得含路径分隔符/盘符冒号，实际 {fname}"
        );
        assert!(!fname.contains("github.com"), "产物文件名不得含 URL 片段，实际 {fname}");

        println!("--- 3) install_update 装进沙箱正式名 ---");
        let final_path = dir.join("tui-project-manager.exe");
        let old_path = dir.join("tui-project-manager.exe.old");
        std::fs::copy(std::env::current_exe().unwrap(), &final_path).unwrap();
        let new_fp = fnv(&new_file);
        let msgs = Msgs::new();
        let outcome = install_update(&new_file, &final_path, &old_path, &|m| msgs.push(m));
        assert!(matches!(outcome, InstallOutcome::Done));
        assert_eq!(fnv(&final_path), new_fp, "正式名必须是刚下的那个 exe");
        println!("沙箱正式名 = {}", fnv(&final_path));
    }

    /// 对**真实安装目录**跑一遍替换（默认跳过）。要动真文件必须显式给两个环境
    /// 变量，且会在同目录留一份带时间戳的备份：
    ///   TUIPM_LIVE_INSTALL_FINAL=D:\agent\tui-project-manager.exe \
    ///   TUIPM_LIVE_INSTALL_NEW=<刚下载的 exe> \
    ///   cargo test --release -- --ignored live_install_into_real_path --nocapture
    /// 走的是生产同一函数（同样先 copy 正式名成 .old），失败自动回滚。
    #[test]
    #[ignore = "要真动真实安装目录，手动跑并显式给环境变量"]
    fn live_install_into_real_path() {
        let (Ok(final_env), Ok(new_env)) = (
            std::env::var("TUIPM_LIVE_INSTALL_FINAL"),
            std::env::var("TUIPM_LIVE_INSTALL_NEW"),
        ) else {
            println!("跳过：未给 TUIPM_LIVE_INSTALL_FINAL / TUIPM_LIVE_INSTALL_NEW");
            return;
        };
        let final_path = PathBuf::from(final_env);
        let new_file = PathBuf::from(new_env);
        assert!(looks_like_exe(&new_file), "指定的 .new 不是合法 exe");
        let old_path = final_path.with_extension("exe.old");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let backup = final_path.with_extension(format!("exe.bak{stamp}"));
        // 生产流程（start_download）同款备份，且多留一份带时间戳的（.old 会被
        // 下一次更新覆盖，验证期间不动它）。
        std::fs::copy(&final_path, &old_path).unwrap();
        std::fs::copy(&final_path, &backup).unwrap();
        println!("正式名 {} → {}", fnv(&final_path), fnv(&backup));
        let new_fp = fnv(&new_file);

        let msgs = Msgs::new();
        let outcome = install_update(&new_file, &final_path, &old_path, &|m| msgs.push(m));

        match outcome {
            InstallOutcome::Done => {
                assert_eq!(fnv(&final_path), new_fp);
                println!(
                    "装上成功，正式名 = {}；旧版备份 {}",
                    fnv(&final_path),
                    backup.display()
                );
            }
            _ => {
                // 没装上：正式名必须仍是旧版（回滚），否则从 backup 手工恢复。
                assert_eq!(
                    fnv(&final_path),
                    fnv(&backup),
                    "未装上且正式名不是旧版，请用 {} 手工恢复",
                    backup.display()
                );
                println!("未装上，正式名仍是旧版（已回滚）：{}", msgs.joined());
            }
        }
    }
}

#[cfg(test)]
mod vscode_cli_tests {
    use super::ClientApp;

    #[test]
    fn finds_cli_from_path_without_hardcoded_location() {
        let dir = std::env::temp_dir().join(format!("tpm_vscode_cli_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cli = dir.join(if cfg!(windows) { "code.cmd" } else { "code" });
        let _ = std::fs::write(&cli, "");

        let path = std::env::join_paths([dir.clone()]).unwrap();
        assert_eq!(ClientApp::vscode_cli_in(&path), Some(cli));
        let empty = std::env::join_paths(std::iter::empty::<&std::ffi::OsStr>()).unwrap();
        assert_eq!(ClientApp::vscode_cli_in(&empty), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
