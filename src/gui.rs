use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::error::NegError;
use crate::ops;

// 语义 Token：颜色 / 字号 / 间距 / 圆角（0.1.6 GUI 审美改造）
// 保留「打包酱」品牌绿与深色底；绿色只给主操作与关键状态，危险色只给错误。
const BG: Color32 = Color32::from_rgb(19, 21, 22);          // #131516
const SURFACE: Color32 = Color32::from_rgb(27, 30, 31);     // #1b1e1f
const SURFACE_RAISED: Color32 = Color32::from_rgb(34, 38, 39); // #222627
const SURFACE_HOT: Color32 = Color32::from_rgb(20, 41, 31); // #14291f
const FIELD_BG: Color32 = Color32::from_rgb(17, 19, 20);    // #111314
const BORDER: Color32 = Color32::from_rgb(50, 55, 56);      // #323738
const BORDER_STRONG: Color32 = Color32::from_rgb(71, 80, 78); // #47504e
const TEXT: Color32 = Color32::from_rgb(236, 239, 237);     // #ecefed
const MUTED: Color32 = Color32::from_rgb(169, 180, 174);    // #a9b4ae
const ACCENT: Color32 = Color32::from_rgb(15, 220, 120);    // #0fdc78 品牌绿
const ACCENT_HOVER: Color32 = Color32::from_rgb(46, 230, 143); // #2ee68f
const ACCENT_PRESSED: Color32 = Color32::from_rgb(11, 194, 104); // #0bc268
const ACCENT_SOFT: Color32 = Color32::from_rgb(18, 58, 40); // #123a28
const ON_ACCENT: Color32 = Color32::from_rgb(0, 48, 26);    // #00301a
const DISABLED_TEXT: Color32 = Color32::from_rgb(141, 153, 147); // #8d9993
const DANGER: Color32 = Color32::from_rgb(255, 123, 123);   // #ff7b7b
const DANGER_BG: Color32 = Color32::from_rgb(58, 29, 29);   // #3a1d1d
const SUCCESS_BG: Color32 = Color32::from_rgb(18, 46, 32);  // #122e20
const FOCUS_RING: Color32 = Color32::from_rgb(122, 240, 184); // #7af0b8

// 字号阶梯（egui 像素≈逻辑点）
const F_TITLE: f32 = 24.0;
const F_HERO: f32 = 30.0;
const F_SECTION: f32 = 16.0;
const F_LEAD: f32 = 15.0;
const F_BODY: f32 = 13.0;
const F_CAPTION: f32 = 12.0;

// 间距节奏：4 / 8 倍数
const S4: f32 = 4.0;
const S8: f32 = 8.0;
const S12: f32 = 12.0;
const S16: f32 = 16.0;
const S20: f32 = 20.0;

const RADIUS: f32 = 10.0;
const RADIUS_SM: f32 = 8.0;

/// 窗口/任务栏图标：assets/icon64.rgba（64x64 原始 RGBA，由 make_icon 生成）
const ICON_RGBA: &[u8] = include_bytes!("../assets/icon64.rgba");

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Pack,
    Unpack,
}

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    Zh,
    En,
}

/// 单开门：一栏，打包 / 还原切着用；双开门：左右两栏各干各的
#[derive(Clone, Copy, PartialEq)]
enum Door {
    Single,
    Double,
}

/// 开门方式和语言记在用户目录里，下次打开还是上次的样子
#[derive(Clone, Copy)]
struct Prefs {
    door: Door,
    lang: Lang,
    /// 解压成功后是否删除原文件（默认关，勾过就记住）
    delete_src: bool,
}

fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("pakgate").join("settings.txt")
}

impl Prefs {
    fn load() -> Self {
        let mut prefs = Self {
            door: Door::Double,
            lang: Lang::Zh,
            delete_src: false,
        };
        let Ok(text) = std::fs::read_to_string(settings_path()) else {
            return prefs;
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match (key.trim(), value.trim()) {
                ("door", "single") => prefs.door = Door::Single,
                ("door", "double") => prefs.door = Door::Double,
                ("lang", "en") => prefs.lang = Lang::En,
                ("lang", "zh") => prefs.lang = Lang::Zh,
                ("delete_src", "1") => prefs.delete_src = true,
                ("delete_src", "0") => prefs.delete_src = false,
                _ => {}
            }
        }
        prefs
    }

    fn save(&self) {
        let path = settings_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let door = if self.door == Door::Single {
            "single"
        } else {
            "double"
        };
        let lang = if self.lang == Lang::En { "en" } else { "zh" };
        let del = if self.delete_src { "1" } else { "0" };
        let _ = std::fs::write(path, format!("door={door}\nlang={lang}\ndelete_src={del}\n"));
    }
}

/// 同一句话的中英两份，按当前语言挑一份
macro_rules! tfmt {
    ($en:expr, $zh:literal, $en_text:literal $(, $arg:expr)*) => {
        if $en {
            format!($en_text $(, $arg)*)
        } else {
            format!($zh $(, $arg)*)
        }
    };
}

enum Phase {
    Idle,
    Running,
    Done,
    Failed,
}

enum Msg {
    Progress(f32),
    /// 套娃里某一层要密码，界面得弹个输入框
    Ask { layer: u32, kind: &'static str, retry: bool },
    Finished(Result<String, String>),
}

/// 正在等用户输入哪一层的密码
struct AskState {
    layer: u32,
    kind: &'static str,
    /// 上一次给的密码不对，正在重试
    retry: bool,
    input: String,
}

pub struct App {
    /// 打包源：可以一次拖进来好几个，打成一个包
    srcs: Vec<PathBuf>,
    /// 只要有一个文件夹就是真
    src_is_dir: bool,
    src_files: u64,
    src_bytes: u64,
    engine: Option<PathBuf>,
    key: Option<PathBuf>,
    /// 拖进来的是旧格式（zip / 7z / rar）时，走兼容解压
    legacy: Option<ops::LegacyKind>,
    key_needs_password: bool,
    key_is_dir: bool,
    /// 两栏各记各的密码，互不干扰
    pack_pw: String,
    unpack_pw: String,
    /// 上锁：产出「门 + 钥匙」；不上锁：产出双击即开的包
    lock: bool,
    sfx: bool,
    self_is_sfx: bool,
    self_locked: bool,
    readonly: bool,
    phase: Phase,
    progress: f32,
    /// 这一趟开始的时间（跑动中用来显示已用时间）
    started: Option<std::time::Instant>,
    /// 这一趟总共用了多久（结束后定格显示）
    elapsed: Option<std::time::Duration>,
    status: String,
    detail: String,
    rx: Option<Receiver<Msg>>,
    topmost_released: bool,
    /// 解完之后继续往里解（俄罗斯套娃）
    auto_deep: bool,
    /// 解压成功后删除原文件（默认关，每次启动不记住）
    delete_src: bool,
    /// 等密码时给后台线程回话的口子
    ask_reply: Option<std::sync::mpsc::Sender<Option<String>>>,
    pending_ask: Option<AskState>,
    /// 密码本：一行一个，存在用户目录里，解包时自动挨个试
    pwbook_text: String,
    pwbook_path: PathBuf,
    pwbook_saved: String,
    /// 这一趟是哪一栏在跑
    job: Option<Mode>,
    /// 两栏各自的范围，拖拽按落点分派
    pack_rect: egui::Rect,
    unpack_rect: egui::Rect,
    /// 开门方式与语言
    prefs: Prefs,
    /// 单开门下当前看的是哪一栏
    single_tab: Mode,
}

pub fn run(readonly: bool, initial: Vec<PathBuf>) -> Result<(), String> {
    let prefs = Prefs::load();
    let en = prefs.lang == Lang::En;
    let title = match (readonly, en) {
        (true, false) => "打包酱 · 开门",
        (true, true) => "pakgate · opener",
        (false, false) => "打包酱",
        (false, true) => "pakgate",
    };
    // 单开门收窄，双开门铺开；只开门的那份一栏就够
    let (w, h, min_w, min_h) = if readonly {
        (640.0, 640.0, 520.0, 560.0)
    } else if prefs.door == Door::Single {
        (660.0, 640.0, 600.0, 580.0)
    } else {
        (1000.0, 640.0, 880.0, 580.0)
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([w, h])
            .with_min_inner_size([min_w, min_h])
            .with_icon(egui::IconData {
                rgba: ICON_RGBA.to_vec(),
                width: 64,
                height: 64,
            })
            .with_window_level(egui::WindowLevel::AlwaysOnTop),
        ..Default::default()
    };
    eframe::run_native(
        "pakgate",
        options,
        Box::new(move |cc| {
            Ok(Box::new(App::new(cc, readonly, prefs, initial)) as Box<dyn eframe::App>)
        }),
    )
    .map_err(|e| e.to_string())
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // 优先等线（TTF，现代），退到黑体，最后才动雅黑 TTC
    let candidates = [
        "C:/Windows/Fonts/Deng.ttf",
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/msyh.ttc",
    ];
    for path in candidates {
        if let Ok(data) = std::fs::read(path) {
            fonts
                .font_data
                .insert("cjk".to_owned(), egui::FontData::from_owned(data));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

/// 勾选项标题的配色：能用且已勾上给绿色，用不了给禁用色，其余保持正常。
fn opt_text(text: &str, on: bool, usable: bool) -> RichText {
    let color = if !usable {
        DISABLED_TEXT
    } else if on {
        ACCENT
    } else {
        TEXT
    };
    RichText::new(text).size(F_BODY).color(color)
}

/// 解完删原文件：包本体 + 拆分自解压的启动器 + 钥匙，直接删、不进回收站。
/// 返回删掉的文件数；有删不掉的就带上原因。
fn remove_sources(engine: &Path, key: Option<&Path>) -> Result<usize, String> {
    let mut targets: Vec<PathBuf> = vec![engine.to_path_buf()];
    // 拆分自解压：数据在 .negdata，启动器是同名 .exe
    let is_data = engine
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ops::DATA_SUFFIX));
    if is_data {
        let launcher = engine.with_extension("exe");
        if launcher.is_file() {
            targets.push(launcher);
        }
    }
    if let Some(k) = key {
        if !targets.iter().any(|t| t == k) {
            targets.push(k.to_path_buf());
        }
    }
    let mut failed: Vec<String> = Vec::new();
    for t in &targets {
        if let Err(e) = std::fs::remove_file(t) {
            failed.push(format!("{}（{e}）", t.display()));
        }
    }
    if failed.is_empty() {
        Ok(targets.len())
    } else {
        Err(failed.join("；"))
    }
}

fn setup_theme(ctx: &egui::Context) {
    // 锁定深色主题：系统亮色下不让 egui 切到 light style（否则 TextEdit 会变白底）
    ctx.set_theme(egui::Theme::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = BG;
    visuals.extreme_bg_color = FIELD_BG;
    visuals.faint_bg_color = SURFACE;
    visuals.override_text_color = Some(TEXT);
    visuals.hyperlink_color = ACCENT;
    visuals.warn_fg_color = MUTED;
    visuals.error_fg_color = DANGER;
    visuals.selection.bg_fill = ACCENT_SOFT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT);

    let rounding = egui::Rounding::same(RADIUS_SM);
    visuals.widgets.noninteractive.rounding = rounding;
    visuals.widgets.inactive.rounding = rounding;
    visuals.widgets.hovered.rounding = rounding;
    visuals.widgets.active.rounding = rounding;
    visuals.widgets.open.rounding = rounding;

    visuals.widgets.noninteractive.bg_fill = SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = SURFACE;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, MUTED);
    visuals.widgets.inactive.bg_fill = SURFACE;
    visuals.widgets.inactive.weak_bg_fill = SURFACE;
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER_STRONG);
    visuals.widgets.hovered.bg_fill = SURFACE_RAISED;
    visuals.widgets.hovered.weak_bg_fill = SURFACE_RAISED;
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, BORDER_STRONG);
    visuals.widgets.active.bg_fill = SURFACE_HOT;
    visuals.widgets.active.weak_bg_fill = SURFACE_HOT;
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.open.bg_fill = SURFACE_RAISED;
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);

    ctx.set_visuals(visuals);
}

/// 键盘焦点环：Tab / 方向键到达控件时给 2px 高对比绿环，不被自定义描边盖住。
fn focus_ring(ui: &egui::Ui, resp: &egui::Response) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            resp.rect.expand(2.0),
            egui::Rounding::same(RADIUS),
            egui::Stroke::new(2.0_f32, FOCUS_RING),
        );
    }
}

/// 幽灵按钮：用于「选择文件」「F5 重置」等低频操作，无框但不失命中区与焦点态。
fn ghost_button(
    ui: &mut egui::Ui,
    text: &str,
    min_height: f32,
    tip: &str,
) -> egui::Response {
    // 不设 .fill()，让 egui 的 inactive/hovered/active weak_bg_fill 自动生效
    let resp = ui.add(
        egui::Button::new(RichText::new(text).size(F_CAPTION).color(MUTED))
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::TRANSPARENT))
            .min_size(Vec2::new(0.0, min_height)),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    focus_ring(ui, &resp);
    resp.on_hover_text(tip)
}

/// 虚线矩形：拖放区未激活时比实线更克制，拖入时换成 2px 品牌绿实线。
fn dashed_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    color: Color32,
    width: f32,
    dash: f32,
) {
    let gap = dash * 0.65;
    let edges = [
        (rect.min, egui::pos2(rect.max.x, rect.min.y)),
        (egui::pos2(rect.max.x, rect.min.y), rect.max),
        (rect.max, egui::pos2(rect.min.x, rect.max.y)),
        (egui::pos2(rect.min.x, rect.max.y), rect.min),
    ];
    for (a, b) in edges {
        let len = (b - a).length();
        if len <= 0.0 {
            continue;
        }
        let dir = (b - a) / len;
        let mut t = 0.0;
        while t < len {
            let end = (t + dash).min(len);
            painter.line_segment(
                [a + dir * t, a + dir * end],
                egui::Stroke::new(width, color),
            );
            t += dash + gap;
        }
    }
}

/// 统一暗色输入框：避免 egui 默认白底刺眼，并给足 28pt 命中高度与焦点环。
fn field_edit(ui: &mut egui::Ui, text: &mut String, hint: &str, password: bool) -> egui::Response {
    field_edit_tinted(ui, text, hint, password, None)
}

/// 同上，但可以指定提示文字颜色（只在“生效”时传 ACCENT）。
fn field_edit_tinted(
    ui: &mut egui::Ui,
    text: &mut String,
    hint: &str,
    password: bool,
    hint_color: Option<Color32>,
) -> egui::Response {
    let mut edit = egui::TextEdit::singleline(text)
        .password(password)
        .frame(true)
        .desired_width(f32::INFINITY)
        .min_size(Vec2::new(0.0, 28.0));
    edit = match hint_color {
        Some(c) => edit.hint_text(RichText::new(hint).color(c)),
        None => edit.hint_text(hint),
    };
    let resp = ui.add(edit);
    focus_ring(ui, &resp);
    resp
}

/// 单开门标题旁的小箭头：点一下翻到另一面；28pt 命中区。
fn arrow_button(ui: &mut egui::Ui, glyph: &str, tip: &str) -> bool {
    let resp = ui.add(
        egui::Button::new(RichText::new(glyph).size(F_LEAD).color(MUTED))
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .min_size(Vec2::new(28.0, 28.0)),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    focus_ring(ui, &resp);
    resp.on_hover_text(tip).clicked()
}

/// 把用时写成人话：不到一分钟给到 0.1 秒，再长就换成「分 秒」。
fn format_elapsed(d: std::time::Duration, en: bool) -> String {
    let secs = d.as_secs_f64();
    if en {
        if secs < 60.0 {
            format!("{secs:.1}s")
        } else if secs < 3600.0 {
            format!("{}m {:02}s", (secs / 60.0) as u64, secs as u64 % 60)
        } else {
            format!("{}h {:02}m", (secs / 3600.0) as u64, (secs % 3600.0) as u64 / 60)
        }
    } else if secs < 60.0 {
        format!("用时 {secs:.1} 秒")
    } else if secs < 3600.0 {
        format!("用时 {} 分 {:02} 秒", (secs / 60.0) as u64, secs as u64 % 60)
    } else {
        format!(
            "用时 {} 小时 {:02} 分",
            (secs / 3600.0) as u64,
            (secs % 3600.0) as u64 / 60
        )
    }
}

/// 顶部小切换按钮：选中态淡绿底+品牌绿字，未选中正常文字色（不再灰字），28pt 高。
fn seg_button(ui: &mut egui::Ui, text: &str, selected: bool) -> bool {
    let (fill, color, stroke) = if selected {
        (
            ACCENT_SOFT,
            ACCENT,
            egui::Stroke::new(1.0_f32, ACCENT),
        )
    } else {
        (SURFACE, TEXT, egui::Stroke::new(1.0_f32, BORDER))
    };
    let resp = ui
        .scope(|ui| {
            ui.visuals_mut().widgets.inactive.weak_bg_fill = fill;
            ui.add(
                egui::Button::new(RichText::new(text).size(F_CAPTION).color(color))
                    .stroke(stroke)
                    .min_size(Vec2::new(0.0, 28.0)),
            )
        })
        .inner;
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    focus_ring(ui, &resp);
    resp.clicked()
}

impl App {
    /// 跑动中显示已经花了多久，结束后定格成总用时。
    fn time_text(&self) -> Option<String> {
        let d = match self.phase {
            Phase::Running => self.started.map(|t| t.elapsed())?,
            Phase::Done | Phase::Failed => self.elapsed?,
            Phase::Idle => return None,
        };
        Some(format_elapsed(d, self.is_en()))
    }

    fn is_en(&self) -> bool {
        self.prefs.lang == Lang::En
    }

    /// 中英两版的同一句话，按当前语言挑
    fn tr<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        if self.is_en() {
            en
        } else {
            zh
        }
    }

    fn set_lang(&mut self, lang: Lang, ctx: &egui::Context) {
        if self.prefs.lang == lang {
            return;
        }
        self.prefs.lang = lang;
        self.prefs.save();
        let title = if lang == Lang::En {
            if self.readonly { "pakgate · opener" } else { "pakgate" }
        } else if self.readonly {
            "打包酱 · 开门"
        } else {
            "打包酱"
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.to_string()));
    }

    /// 换开门方式时顺手把窗口改成合适的宽窄
    fn set_door(&mut self, door: Door, ctx: &egui::Context) {
        if self.prefs.door == door {
            return;
        }
        self.prefs.door = door;
        self.prefs.save();
        let size = match door {
            Door::Single => Vec2::new(660.0, 640.0),
            Door::Double => Vec2::new(1000.0, 640.0),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
    }

    fn new(
        cc: &eframe::CreationContext<'_>,
        readonly: bool,
        prefs: Prefs,
        initial: Vec<PathBuf>,
    ) -> Self {
        setup_fonts(&cc.egui_ctx);
        setup_theme(&cc.egui_ctx);

        // 如果自己就是一扇自解压门（或拆分启动器），直接把门放进还原栏
        let self_exe = std::env::current_exe().ok();
        let self_pkg = self_exe.as_ref().and_then(|p| ops::resolve_package(p));
        let self_info = self_pkg.as_ref().and_then(|p| ops::sfx_info(p));
        let self_is_sfx = self_info.is_some();
        let self_locked = self_info.map(|i| i.locked).unwrap_or(false);
        let engine = if self_is_sfx { self_pkg } else { None };

        let mut app = Self {
            srcs: Vec::new(),
            src_is_dir: false,
            src_files: 0,
            src_bytes: 0,
            engine,
            key: None,
            legacy: None,
            key_needs_password: false,
            key_is_dir: false,
            pack_pw: String::new(),
            unpack_pw: String::new(),
            lock: self_locked,
            sfx: true,
            self_is_sfx,
            self_locked,
            readonly,
            phase: Phase::Idle,
            progress: 0.0,
            started: None,
            elapsed: None,
            status: String::new(),
            detail: String::new(),
            rx: None,
            topmost_released: false,
            auto_deep: true,
            delete_src: prefs.delete_src,
            ask_reply: None,
            pending_ask: None,
            pwbook_text: {
                let p = Self::default_pwbook_path();
                std::fs::read_to_string(&p).unwrap_or_default()
            },
            pwbook_path: Self::default_pwbook_path(),
            pwbook_saved: String::new(),
            job: None,
            pack_rect: egui::Rect::NOTHING,
            unpack_rect: egui::Rect::NOTHING,
            prefs,
            single_tab: if readonly { Mode::Unpack } else { Mode::Pack },
        };
        app.pwbook_saved = app.pwbook_text.clone();
        // 命令行/文件关联带上来的压缩包：直接放进还原栏
        if !initial.is_empty() {
            app.single_tab = Mode::Unpack;
            app.accept(Mode::Unpack, initial);
        }
        app
    }

    fn default_pwbook_path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("pakgate").join("passwords.txt")
    }

    /// 密码本：一行一个，空行和 # 开头的行不算
    fn book_list(text: &str) -> Vec<String> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        text.lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect()
    }

    fn save_pwbook(&mut self) {
        if self.pwbook_text == self.pwbook_saved {
            return;
        }
        if let Some(dir) = self.pwbook_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::write(&self.pwbook_path, &self.pwbook_text).is_ok() {
            self.pwbook_saved = self.pwbook_text.clone();
        }
    }

    fn reset_result(&mut self) {
        self.phase = Phase::Idle;
        self.progress = 0.0;
        self.started = None;
        self.elapsed = None;
        self.status.clear();
        self.detail.clear();
        self.rx = None;
        self.ask_reply = None;
        self.pending_ask = None;
        self.job = None;
    }

    /// F5 / Ctrl+R：把这一趟彻底清空，回到刚打开的样子。
    /// 后台任务就算卡死了也能脱身：丢掉接收端，那个线程自己跑完就结束了。
    fn reset_all(&mut self) {
        let was_running = matches!(self.phase, Phase::Running);
        self.rx = None;
        self.reset_result();
        self.pack_pw.clear();
        self.unpack_pw.clear();
        self.srcs.clear();
        self.src_is_dir = false;
        self.src_files = 0;
        self.src_bytes = 0;
        self.key = None;
        self.legacy = None;
        self.key_needs_password = false;
        self.key_is_dir = false;
        // 自己就是门的时候不能把门丢了，其余情况清空
        if !self.self_is_sfx {
            self.engine = None;
        }
        self.lock = self.self_locked;
        self.sfx = true;
        self.status = if was_running {
            self.tr(
                "已重置（刚才那趟不再理会）",
                "reset (previous run ignored)",
            )
            .to_string()
        } else {
            self.tr("已重置", "reset").to_string()
        };
    }

    /// 把选中的文件/文件夹设为打包源，顺便统计大小；可以一次给好几个。
    fn set_sources(&mut self, paths: Vec<PathBuf>) {
        let mut srcs: Vec<PathBuf> = Vec::new();
        let mut files = 0u64;
        let mut bytes = 0u64;
        let mut any_dir = false;
        for path in paths {
            if !path.exists() || srcs.contains(&path) {
                continue;
            }
            if path.is_dir() {
                any_dir = true;
                match ops::scan_dir(&path) {
                    Ok((f, b)) => {
                        files += f;
                        bytes += b;
                    }
                    Err(_) => {}
                }
            } else {
                files += 1;
                bytes += std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            }
            srcs.push(path);
        }
        if srcs.is_empty() {
            return;
        }
        self.srcs = srcs;
        self.src_is_dir = any_dir;
        self.src_files = files;
        self.src_bytes = bytes;
        self.reset_result();
    }

    /// 接收拖进来的文件：拖到左栏就打成一个包，拖到右栏就按还原处理。
    fn accept(&mut self, which: Mode, paths: Vec<PathBuf>) {
        if matches!(self.phase, Phase::Running) {
            return;
        }
        match which {
            Mode::Pack => {
                let all: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
                if !all.is_empty() {
                    self.set_sources(all);
                }
            }
            Mode::Unpack => {
                for p in paths {
                    if !p.is_file() {
                        continue;
                    }
                    let is_key = p
                        .extension()
                        .map(|e| e.eq_ignore_ascii_case("neg"))
                        .unwrap_or(false);
                    if is_key {
                        self.key = Some(p);
                    } else {
                        // 先看文件头：改过后缀（photo.png 其实是 zip）也认得
                        self.legacy = ops::sniff_legacy(&p);
                        self.engine = Some(ops::resolve_package(&p).unwrap_or(p));
                    }
                }
                self.refresh_key_flags();
                self.unpack_pw.clear();
                self.reset_result();
            }
        }
    }

    /// 从钥匙里读出这项任务需不需要密码、还原出来是文件还是文件夹。
    fn refresh_key_flags(&mut self) {
        self.key_needs_password = false;
        self.key_is_dir = false;
        if let Some(key) = &self.key {
            if let Ok(k) = ops::read_key(key) {
                self.key_needs_password = k.needs_password();
                self.key_is_dir = k.is_dir();
            }
        }
    }

    fn pump(&mut self) {
        let mut finished = None;
        if let Some(rx) = &self.rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    Msg::Progress(p) => self.progress = p,
                    Msg::Ask { layer, kind, retry } => {
                        self.pending_ask = Some(AskState {
                            layer,
                            kind,
                            retry,
                            input: String::new(),
                        });
                        self.status = if retry {
                            tfmt!(
                                self.is_en(),
                                "第 {layer} 层（{kind}）密码不对，再试一次",
                                "layer {layer} ({kind}): wrong password, try again"
                            )
                        } else {
                            tfmt!(
                                self.is_en(),
                                "第 {layer} 层（{kind}）要密码",
                                "layer {layer} ({kind}) needs a password"
                            )
                        };
                    }
                    Msg::Finished(r) => finished = Some(r),
                }
            }
        }
        if let Some(result) = finished {
            self.rx = None;
            self.ask_reply = None;
            self.pending_ask = None;
            self.progress = 1.0;
            // 计时定格：成功失败都记下用了多久
            self.elapsed = self.started.take().map(|t| t.elapsed());
            match result {
                Ok(detail) => {
                    self.phase = Phase::Done;
                    self.status = self.tr("完成", "done").to_string();
                    self.detail = detail;
                }
                Err(message) => {
                    self.phase = Phase::Failed;
                    self.status = message;
                    self.detail.clear();
                }
            }
        }
    }

    fn start(&mut self, which: Mode, ctx: &egui::Context) {
        self.job = Some(which);
        let (srcs, engine, key) = (self.srcs.clone(), self.engine.clone(), self.key.clone());
        let legacy = self.legacy;
        let lock = self.lock;
        let sfx = if lock { self.sfx } else { true };
        // 密码：打包只在上锁时用；还原时只要填了就用
        let typed = match which {
            Mode::Pack => &self.pack_pw,
            Mode::Unpack => &self.unpack_pw,
        };
        let password = if typed.is_empty() {
            None
        } else {
            Some(typed.clone())
        };
        let pack_password = password.clone();
        let auto_deep = self.auto_deep;
        let delete_src = which == Mode::Unpack && self.delete_src;
        let book = Self::book_list(&self.pwbook_text);

        let (tx, rx) = mpsc::channel::<Msg>();
        self.rx = Some(rx);
        let (reply_tx, reply_rx) = mpsc::channel::<Option<String>>();
        self.ask_reply = Some(reply_tx);
        self.pending_ask = None;
        self.phase = Phase::Running;
        self.progress = 0.0;
        self.started = Some(std::time::Instant::now());
        self.elapsed = None;
        self.status = self.tr("处理中…", "working…").to_string();
        self.detail.clear();
        let en = self.is_en();

        let gui_ctx = ctx.clone();
        std::thread::spawn(move || {
            let tx_progress = tx.clone();
            let ctx_progress = gui_ctx.clone();
            let mut progress = move |done: u64, total: u64| {
                let p = if total == 0 {
                    1.0
                } else {
                    done as f32 / total as f32
                };
                let _ = tx_progress.send(Msg::Progress(p.clamp(0.0, 1.0)));
                ctx_progress.request_repaint();
            };

            // 套娃里某一层要密码：把问题丢回界面，等用户输入
            let tx_ask = tx.clone();
            let ctx_ask = gui_ctx.clone();
            let mut ask = move |layer: u32, kind: &'static str, retry: bool| -> Option<String> {
                if tx_ask.send(Msg::Ask { layer, kind, retry }).is_err() {
                    return None;
                }
                ctx_ask.request_repaint();
                reply_rx.recv().ok().flatten()
            };

            let result = match which {
                Mode::Pack => if srcs.is_empty() {
                    Err(if en {
                        "nothing selected to pack".to_string()
                    } else {
                        "还没有选择要打包的文件或文件夹".to_string()
                    })
                } else {
                    // 多选时按第一项所在的文件夹取名：D:\照片 里选三个文件 → 照片.exe
                    let base = if srcs.len() == 1 {
                        srcs[0].clone()
                    } else {
                        srcs[0]
                            .parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_else(|| srcs[0].clone())
                    };
                    let engine_path = ops::default_engine_path(&base, None, sfx);
                    let key_path = ops::default_key_path(&base, None);
                    ops::pack_sources(
                        &srcs,
                        &engine_path,
                        if lock { Some(&key_path) } else { None },
                        pack_password.as_deref(),
                        sfx,
                        &mut progress,
                    )
                        .map(|info| {
                            let mut detail = tfmt!(
                                en,
                                "解压器  {}\n{}",
                                "Package  {}\n{}",
                                info.engine.display(),
                                ops::human_size(info.size)
                            );
                            if info.is_dir {
                                detail.push_str(&tfmt!(
                                    en,
                                    "（{} 个文件 / {} 个目录）",
                                    " ({} files / {} folders)",
                                    info.files,
                                    info.dirs
                                ));
                            }
                            if info.is_sfx {
                                detail.push_str(if info.locked {
                                    if en {
                                        "\nDouble-click it to open this door"
                                    } else {
                                        "\n双击它就能打开这扇门"
                                    }
                                } else if en {
                                    "\nDouble-click to unpack — no key needed"
                                } else {
                                    "\n双击它就能还原，不需要钥匙"
                                });
                            }
                            if let Some(data) = &info.data_file {
                                detail.push_str(&tfmt!(
                                    en,
                                    "\n\n数据文件  {}\n体积超过 {}，exe 只放启动器，两个文件要放在一起",
                                    "\n\nData file  {}\nOver {} — the exe only holds the launcher; keep both files together",
                                    data.display(),
                                    ops::human_size(ops::MAX_SFX_SELF)
                                ));
                            }
                            if info.is_lz4 {
                                detail.push_str(&tfmt!(
                                    en,
                                    "\n明文 {} → 门内 {}",
                                    "\nplain {} → packed {}",
                                    ops::human_size(info.plain_size),
                                    ops::human_size(info.size)
                                ));
                            }
                            if let Some(key_path) = &info.key_file {
                                let tag = if info.password {
                                    if en { " (password protected)" } else { "（密码保护）" }
                                } else {
                                    ""
                                };
                                detail.push_str(&tfmt!(
                                    en,
                                    "\n\n钥匙    {}\n1,024 字节{}",
                                    "\n\nKey     {}\n1,024 bytes{}",
                                    key_path.display(),
                                    tag
                                ));
                            }
                            detail
                        })
                        .map_err(|e| e.message())
                },
                Mode::Unpack => {
                    (|| -> Result<String, String> {
                        let engine = engine.ok_or_else(|| {
                            if en {
                                "need both the package and its 1KB key".to_string()
                            } else {
                                "需要同时提供解压器和 1KB 钥匙".to_string()
                            }
                        })?;
                        let out = ops::default_out_path(&engine, None);
                        let unlocked = matches!(ops::sfx_info(&engine), Some(i) if !i.locked);

                        // 先试密码框，再按顺序试密码本；谁先开用谁
                        let mut attempts: Vec<Option<String>> = Vec::new();
                        attempts.push(password.clone());
                        for b in &book {
                            if password.as_ref() != Some(b) && !attempts.iter().flatten().any(|x| x == b) {
                                attempts.push(Some(b.clone()));
                            }
                        }

                        let mut try_once = |pw: Option<&str>| -> crate::error::NegResult<(ops::UnpackInfo, String)> {
                            if let Some(kind) = legacy {
                                ops::unpack_legacy(&engine, &out, pw, &mut progress)
                                    .map(|info| {
                                        let why = if en { kind.why_slow_en() } else { kind.why_slow() };
                                        (info, format!("\n{why}"))
                                    })
                            } else if unlocked {
                                ops::unpack_plain(&engine, &out, pw, &mut progress)
                                    .map(|info| (info, String::new()))
                            } else if let Some(key) = key.as_ref() {
                                ops::unpack(&engine, key, &out, pw, &mut progress)
                                    .map(|info| {
                                        let note = if en {
                                            "\nintegrity verified".to_string()
                                        } else {
                                            "\n完整性校验通过".to_string()
                                        };
                                        (info, note)
                                    })
                            } else {
                                Err(NegError::NoKey)
                            }
                        };

                        let mut opened: Option<(ops::UnpackInfo, String, Option<String>)> = None;
                        let mut last: Option<NegError> = None;
                        for pw in &attempts {
                            match try_once(pw.as_deref()) {
                                Ok((info, note)) => {
                                    opened = Some((info, note, pw.clone()));
                                    break;
                                }
                                Err(e) => {
                                    let pw_problem = ops::looks_like_password(&e);
                                    last = Some(e);
                                    if !pw_problem {
                                        break;
                                    }
                                }
                            }
                        }

                        let (info, note, used_pw) = match opened {
                            Some(v) => v,
                            None => {
                                let tried = attempts.iter().flatten().count();
                                let pw_problem =
                                    last.as_ref().map(ops::looks_like_password).unwrap_or(false);
                                if pw_problem && tried > 1 {
                                    return Err(tfmt!(
                                        en,
                                        "密码都不对：密码框加密码本一共试了 {} 个",
                                        "no password worked: tried {} (typed + book)",
                                        tried
                                    ));
                                }
                                return Err(last.map(|e| e.message()).unwrap_or_else(|| {
                                    if en {
                                        "cannot open this file".to_string()
                                    } else {
                                        "打不开这个文件".to_string()
                                    }
                                }));
                            }
                        };

                        let mut files = info.files;
                        let mut dirs = info.dirs;
                        let mut deep_note = String::new();
                        if auto_deep {
                            let nested = ops::unpack_nested(
                                &info.out,
                                used_pw.as_deref(),
                                &book,
                                &mut ask,
                                &mut progress,
                            )
                            .map_err(|e| e.message())?;
                            if nested.layers > 0 {
                                files = nested.files;
                                dirs = nested.dirs;
                                deep_note = tfmt!(
                                    en,
                                    "\n里面还套了 {} 层，已经一路解到底",
                                    "\n{} more layers inside — unpacked all the way",
                                    nested.layers
                                );
                            }
                        }
                        let text = if info.out.is_dir() {
                            tfmt!(
                                en,
                                "已还原到文件夹  {}\n{} 个文件 / {} 个目录{}{}",
                                "Restored to folder  {}\n{} files / {} folders{}{}",
                                info.out.display(),
                                files,
                                dirs,
                                note,
                                deep_note
                            )
                        } else {
                            tfmt!(
                                en,
                                "已还原到文件  {}\n完整性校验通过{}",
                                "Restored to file  {}\nintegrity verified{}",
                                info.out.display(),
                                deep_note
                            )
                        };
                        // 勾了「解压成功后删除原文件」：解完才删，失败不动原文件
                        let text = if delete_src {
                            match remove_sources(&engine, key.as_deref()) {
                                Ok(n) => format!(
                                    "{text}{}",
                                    tfmt!(
                                        en,
                                        "\n原文件已删除（{} 个）",
                                        "\ndeleted {} source file(s)",
                                        n
                                    )
                                ),
                                Err(why) => format!(
                                    "{text}{}",
                                    tfmt!(
                                        en,
                                        "\n已解出，但原文件没删掉：{}",
                                        "\nextracted, but could not delete source: {}",
                                        why
                                    )
                                ),
                            }
                        } else {
                            text
                        };
                        Ok(text)
                    })()
                }
            };

            let _ = tx.send(Msg::Finished(result));
            gui_ctx.request_repaint();
        });
    }

    fn header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(self.tr("打包酱", "pakgate"))
                    .size(F_TITLE)
                    .strong()
                    .color(TEXT),
            );
            if !self.is_en() {
                ui.add_space(S4);
                ui.label(RichText::new("pakgate").size(F_CAPTION).color(MUTED));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = S8;
                let en = self.is_en();
                if seg_button(ui, "EN", en) && !en {
                    self.set_lang(Lang::En, ctx);
                }
                if seg_button(ui, "中文", !en) && en {
                    self.set_lang(Lang::Zh, ctx);
                }
                if !self.readonly {
                    ui.add_space(S8);
                    let double = self.prefs.door == Door::Double;
                    if seg_button(ui, self.tr("双开门", "Dual"), double) && !double {
                        self.set_door(Door::Double, ctx);
                    }
                    if seg_button(ui, self.tr("单开门", "Single"), !double) && double {
                        self.set_door(Door::Single, ctx);
                    }
                }
            });
        });
        ui.add_space(S12);
        let line = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [egui::pos2(line.min.x, line.min.y), egui::pos2(line.max.x, line.min.y)],
            egui::Stroke::new(1.0_f32, BORDER),
        );
        ui.add_space(S16);
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.header(ui, ctx);
        let subtitle = if self.self_is_sfx {
            if self.self_locked {
                self.tr(
                    "你打开的是门本身。把 1KB 的钥匙拖进来，门才会开。",
                    "This is the door itself. Drag in the 1KB key to open it.",
                )
            } else {
                self.tr(
                    "你打开的是这个包本身。点下面的「开！」就能取回内容。",
                    "This is the package itself. Hit OPEN! below to get the contents.",
                )
            }
        } else if self.readonly {
            self.tr(
                "把门和 1KB 的钥匙拖进来。",
                "Drag the door and its 1KB key here.",
            )
        } else if self.prefs.door == Door::Single {
            self.tr(
                "一扇门，打包还原二选一；← → 切换，文件拖进来就算数。",
                "One door at a time — switch with ← →, then drop files.",
            )
        } else {
            self.tr(
                "左边打包，右边还原；文件拖到哪边就算哪边。",
                "Pack on the left, unpack on the right; drop files on either side.",
            )
        };
        ui.label(RichText::new(subtitle).size(F_BODY).color(MUTED));
        ui.add_space(S20);

        let single = self.readonly || self.prefs.door == Door::Single;
        if single {
            // 单开门：一栏居中，窗口也窄，看着就简洁
            let full = ui.available_rect_before_wrap();
            let width = full.width().min(560.0);
            let pad = ((full.width() - width) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(pad);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        match self.single_tab {
                            Mode::Pack if !self.readonly => self.pack_column(ui, true),
                            _ => self.unpack_column(ui, true),
                        }
                        ui.add_space(S16);
                        let which = if self.readonly {
                            Mode::Unpack
                        } else {
                            self.single_tab
                        };
                        self.action_button(ui, ctx, which, width);
                        self.result_block(ui);
                    },
                );
            });
            self.pack_rect = full;
            self.unpack_rect = full;
        } else {
            ui.columns(2, |cols| {
                let margin = egui::Margin::symmetric(S8, 0.0);
                egui::Frame::none()
                    .inner_margin(margin)
                    .show(&mut cols[0], |ui| {
                        self.pack_rect = ui.max_rect();
                        self.pack_column(ui, false);
                    });
                egui::Frame::none()
                    .inner_margin(margin)
                    .show(&mut cols[1], |ui| {
                        self.unpack_rect = ui.max_rect();
                        self.unpack_column(ui, false);
                    });
            });

            // 两个按钮放在同一行，左右对齐，各自对应上面那一栏
            ui.add_space(S16);
            let gap = S16;
            let width = ((ui.available_width() - gap) / 2.0).max(120.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                self.action_button(ui, ctx, Mode::Pack, width);
                ui.add_space(gap);
                self.action_button(ui, ctx, Mode::Unpack, width);
            });
            self.result_block(ui);
        }

        ui.add_space(S16);
        self.footer(ui);
    }

    /// 进度、状态、套娃密码框、产物详情；两种开门方式共用
    fn result_block(&mut self, ui: &mut egui::Ui) {
        let en = self.is_en();
        let running = matches!(self.phase, Phase::Running);

        if running || !matches!(self.phase, Phase::Idle) {
            ui.add_space(S12);
            ui.add(
                egui::ProgressBar::new(self.progress)
                    .desired_height(10.0)
                    .fill(ACCENT)
                    .show_percentage()
                    .animate(running),
            );
        }
        if !self.status.is_empty() {
            ui.add_space(S8);
            let (symbol, color, fill) = match self.phase {
                Phase::Failed => ("✕ ", DANGER, DANGER_BG),
                Phase::Done => ("✓ ", ACCENT, SUCCESS_BG),
                _ => ("◌ ", TEXT, SURFACE),
            };
            let stroke_color = match self.phase {
                Phase::Failed => DANGER,
                Phase::Done => ACCENT,
                _ => BORDER,
            };
            egui::Frame::none()
                .fill(fill)
                .rounding(egui::Rounding::same(RADIUS_SM))
                .inner_margin(egui::Margin::symmetric(S12, S8))
                .show(ui, |ui| {
                    let top = ui.cursor().min;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{symbol}{}",
                                self.status
                            ))
                            .size(F_BODY)
                            .strong()
                            .color(color),
                        );
                        if let Some(text) = self.time_text() {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(RichText::new(text).size(F_CAPTION).color(MUTED));
                            });
                        }
                    });
                    let bottom = ui.cursor().min;
                    ui.painter().line_segment(
                        [top + egui::vec2(3.0, 0.0), egui::pos2(top.x + 3.0, bottom.y)],
                        egui::Stroke::new(3.0_f32, stroke_color),
                    );
                    if matches!(self.phase, Phase::Failed) {
                        ui.add_space(S4);
                        ui.label(
                            RichText::new(self.tr(
                                "检查包与钥匙是否配对，并确认密码是否正确。",
                                "Check that the package and key match, and that the password is right.",
                            ))
                            .size(F_CAPTION)
                            .color(MUTED),
                        );
                    }
                });
        }

        // 套娃里某一层要密码：就地弹一个输入框，不用重来
        let mut answer: Option<Option<String>> = None;
        if let Some(ask) = self.pending_ask.as_mut() {
            ui.add_space(S12);
            let mut submit = false;
            let mut cancel = false;
            egui::Frame::none()
                .fill(SURFACE)
                .stroke(egui::Stroke::new(1.0_f32, BORDER))
                .rounding(egui::Rounding::same(RADIUS_SM))
                .inner_margin(egui::Margin::same(S12))
                .show(ui, |ui| {
                    let top = ui.cursor().min;
                    ui.label(
                        RichText::new(tfmt!(
                            en,
                            "? 第 {} 层（{}）要密码",
                            "? layer {} ({}) needs a password",
                            ask.layer,
                            ask.kind
                        ))
                        .size(F_BODY)
                        .strong()
                        .color(ACCENT),
                    );
                    ui.add_space(S8);
                    if ask.retry {
                        ui.label(
                            RichText::new(if en {
                                "✕ wrong password last time — try again"
                            } else {
                                "✕ 上一次给的密码不对，再试一次"
                            })
                            .size(F_CAPTION)
                            .color(DANGER),
                        );
                        ui.add_space(S4);
                    }
                    let resp = field_edit(
                        ui,
                        &mut ask.input,
                        if en { "then press Enter" } else { "输完按回车" },
                        true,
                    );
                    if !resp.has_focus() && ask.input.is_empty() {
                        resp.request_focus();
                    }
                    ui.add_space(S8);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = S8;
                        let ok = !ask.input.is_empty();
                        let go = ui.scope(|ui| {
                            ui.visuals_mut().widgets.inactive.weak_bg_fill =
                                if ok { ACCENT } else { SURFACE };
                            ui.add_enabled(
                                ok,
                                egui::Button::new(
                                    RichText::new(if en { "Open this layer" } else { "解开这一层" })
                                        .size(F_CAPTION)
                                        .color(if ok { ON_ACCENT } else { DISABLED_TEXT }),
                                )
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    if ok { ACCENT } else { BORDER },
                                ))
                                .min_size(Vec2::new(120.0, 28.0)),
                            )
                        }).inner;
                        focus_ring(ui, &go);
                        if ghost_button(ui, if en { "Skip" } else { "不问了" }, 28.0, "").clicked() {
                            cancel = true;
                        }
                        if go.clicked()
                            || (ui.input(|i| i.key_pressed(egui::Key::Enter)) && !ask.input.is_empty())
                        {
                            submit = true;
                        }
                    });
                    let bottom = ui.cursor().min;
                    ui.painter().line_segment(
                        [top + egui::vec2(3.0, 0.0), egui::pos2(top.x + 3.0, bottom.y)],
                        egui::Stroke::new(3.0_f32, ACCENT),
                    );
                });
            if submit {
                answer = Some(Some(ask.input.clone()));
            } else if cancel {
                answer = Some(None);
            }
        }
        if let Some(a) = answer {
            if let Some(tx) = &self.ask_reply {
                let _ = tx.send(a.clone());
            }
            self.pending_ask = None;
            self.status = match a {
                Some(_) => self
                    .tr("正在解开下一层…", "opening the next layer…")
                    .to_string(),
                None => self
                    .tr("停下：里面的层不解了", "stopped: nested layers left as-is")
                    .to_string(),
            };
        }
        if !self.detail.is_empty() {
            ui.add_space(S8);
            ui.label(RichText::new(&self.detail).size(F_CAPTION).color(TEXT));
        }
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        let footer = self.tr(
            "双击即开的包，对方不需要装任何东西；上锁的包丢了钥匙就打不开，这是设计。",
            "Nothing to install on the other side; lose the key and the door stays shut — by design.",
        );
        let hint_text = self.tr("F5 重置", "F5 reset");
        ui.horizontal(|ui| {
            ui.label(RichText::new(footer).size(F_CAPTION).color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost_button(ui, hint_text, 28.0, "").clicked() {
                    self.reset_all();
                }
            });
        });
    }

    fn section_header(&self, ui: &mut egui::Ui, title: &str, hint: &str) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).size(F_SECTION).strong().color(TEXT));
            ui.add_space(S8);
            ui.label(RichText::new(hint).size(F_CAPTION).color(MUTED));
        });
    }

    /// 单开门只有一栏：标题两边各挂一个小箭头，点哪边都是翻到另一面
    fn single_header(&mut self, ui: &mut egui::Ui, which: Mode) {
        let title = match which {
            Mode::Pack => self.tr("打包", "Pack"),
            Mode::Unpack => self.tr("还原", "Unpack"),
        };
        let hint = match which {
            Mode::Pack => self.tr(
                "文件 / 文件夹 → 解压器 + 钥匙",
                "files / folders → package + key",
            ),
            Mode::Unpack => self.tr(
                "解压器 + 钥匙 → 文件 / 文件夹",
                "package + key → files / folders",
            ),
        };
        let tip = self.tr("切换打包 / 还原（← →）", "switch Pack / Unpack (← →)");
        let mut flip = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = S8;
            if arrow_button(ui, "‹", tip) {
                flip = true;
            }
            ui.label(RichText::new(title).size(F_SECTION).strong().color(TEXT));
            if arrow_button(ui, "›", tip) {
                flip = true;
            }
            ui.add_space(S4);
            ui.label(RichText::new(hint).size(F_CAPTION).color(MUTED));
        });
        if flip {
            self.single_tab = match self.single_tab {
                Mode::Pack => Mode::Unpack,
                Mode::Unpack => Mode::Pack,
            };
        }
    }

    /// 左栏：打包
    fn pack_column(&mut self, ui: &mut egui::Ui, single: bool) {
        if single {
            self.single_header(ui, Mode::Pack);
        } else {
            let title = self.tr("打包", "Pack");
            let hint = self.tr(
                "文件 / 文件夹 → 解压器 + 钥匙",
                "files / folders → package + key",
            );
            self.section_header(ui, title, hint);
        }
        ui.add_space(S12);
        self.drop_zone(ui, Mode::Pack);
        ui.add_space(S8);
        self.pick_row(ui, Mode::Pack);
        ui.add_space(S12);
        self.password_row(ui, Mode::Pack);
        self.sfx_row(ui);
    }

    /// 右栏：还原
    fn unpack_column(&mut self, ui: &mut egui::Ui, single: bool) {
        if single {
            self.single_header(ui, Mode::Unpack);
        } else {
            let title = self.tr("还原", "Unpack");
            let hint = self.tr(
                "解压器 + 钥匙 → 文件 / 文件夹",
                "package + key → files / folders",
            );
            self.section_header(ui, title, hint);
        }
        ui.add_space(S12);
        self.drop_zone(ui, Mode::Unpack);
        ui.add_space(S8);
        self.pick_row(ui, Mode::Unpack);
        ui.add_space(S12);
        self.password_row(ui, Mode::Unpack);
        self.deep_row(ui);
        self.delete_row(ui);
        self.pwbook_row(ui);
    }

    fn drop_zone(&mut self, ui: &mut egui::Ui, which: Mode) {
        let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        let inside = ui
            .ctx()
            .pointer_hover_pos()
            .map(|p| match which {
                Mode::Pack => self.pack_rect.contains(p),
                Mode::Unpack => self.unpack_rect.contains(p),
            })
            .unwrap_or(false);
        let hovered = hovering && inside;
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 96.0), egui::Sense::click());
        let bg = if hovered { SURFACE_HOT } else { SURFACE };
        ui.painter().rect_filled(rect, RADIUS, bg);
        if hovered {
            ui.painter()
                .rect_stroke(rect, RADIUS, egui::Stroke::new(2.0_f32, ACCENT));
        } else {
            dashed_rect(&ui.painter(), rect.shrink(1.0), BORDER_STRONG, 1.0, 8.0);
        }
        if response.hovered() && !hovered {
            ui.painter()
                .rect_stroke(rect, RADIUS, egui::Stroke::new(1.0_f32, BORDER_STRONG));
        }
        focus_ring(ui, &response);

        let (line1, line2) = self.drop_text(which);
        let title = if hovered {
            self.tr("松开即可放入", "release to drop").to_string()
        } else {
            line1
        };
        let loaded = match which {
            Mode::Pack => !self.srcs.is_empty(),
            Mode::Unpack => self.engine.is_some() || self.key.is_some(),
        };
        let hot = hovered || loaded;
        ui.painter().text(
            rect.center() - egui::vec2(0.0, 8.0),
            egui::Align2::CENTER_CENTER,
            title,
            egui::FontId::proportional(F_LEAD),
            if hot { ACCENT } else { TEXT },
        );
        ui.painter().text(
            rect.center() + egui::vec2(0.0, 18.0),
            egui::Align2::CENTER_CENTER,
            line2,
            egui::FontId::proportional(F_CAPTION),
            if hot { ACCENT } else { MUTED },
        );

        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            self.pick(which, true);
        }
    }

    fn drop_text(&self, which: Mode) -> (String, String) {
        let en = self.is_en();
        match which {
            Mode::Pack => {
                if self.srcs.is_empty() {
                    (
                        self.tr("把文件或文件夹拖到这里", "Drop files or folders here")
                            .to_string(),
                        self.tr(
                            "可以一次拖好几个，会打成一个包",
                            "Several at once — packed into one",
                        )
                        .to_string(),
                    )
                } else if self.srcs.len() == 1 {
                    let path = &self.srcs[0];
                    let name = if self.src_is_dir {
                        format!("{}/", file_name(path))
                    } else {
                        file_name(path)
                    };
                    let info = if self.src_is_dir {
                        tfmt!(
                            en,
                            "{} 个文件 · {}（点击可换）",
                            "{} files · {} (click to change)",
                            self.src_files,
                            ops::human_size(self.src_bytes)
                        )
                    } else {
                        tfmt!(
                            en,
                            "{}（点击可换）",
                            "{} (click to change)",
                            ops::human_size(self.src_bytes)
                        )
                    };
                    (name, info)
                } else {
                    (
                        tfmt!(en, "已选 {} 项", "{} items selected", self.srcs.len()),
                        tfmt!(
                            en,
                            "{} 个文件 · {}（点击可换）",
                            "{} files · {} (click to change)",
                            self.src_files,
                            ops::human_size(self.src_bytes)
                        ),
                    )
                }
            }
            Mode::Unpack => {
                let first = match &self.engine {
                    Some(path) => file_name(path),
                    None => self.tr("还缺解压器", "no package yet").to_string(),
                };
                // 旧格式：说明清楚，免得用户以为是我们慢
                if let Some(kind) = self.legacy {
                    let hint = if en {
                        kind.speed_hint_en()
                    } else {
                        kind.speed_hint()
                    };
                    return (first, tfmt!(en, "{} 格式 · {}", "{} format · {}", kind.name(), hint));
                }
                let second = match &self.engine {
                    Some(engine) => {
                        if matches!(ops::sfx_info(engine), Some(i) if !i.locked) {
                            // 双击即开的包，本来就不需要钥匙
                            if ops::sfx_info(engine).map(|i| i.password).unwrap_or(false) {
                                let n = Self::book_list(&self.pwbook_text).len();
                                if n > 0 {
                                    tfmt!(
                                        en,
                                        "这个包有密码，点「开！」会用密码本里的 {} 个密码挨个试",
                                        "password-protected — OPEN! will try the {} passwords in your book",
                                        n
                                    )
                                } else {
                                    self.tr(
                                        "这个包有密码，填上后点「开！」，也可以先存进下方密码本",
                                        "password-protected — fill it in and hit OPEN!, or save it into the book below first",
                                    )
                                    .to_string()
                                }
                            } else {
                                self.tr("可以还原，不需要钥匙", "ready to open — no key needed").to_string()
                            }
                        } else if self.key.is_some() {
                            if self.key_is_dir {
                                self.tr(
                                    "钥匙已就位，将还原成文件夹",
                                    "key ready — restores to a folder",
                                )
                            } else {
                                self.tr("钥匙已就位，可以还原", "key ready — ready to open")
                            }
                            .to_string()
                        } else {
                            self.tr("还缺那把 1KB 的钥匙（.neg）", "needs the 1KB key (.neg)")
                                .to_string()
                        }
                    }
                    None => {
                        if self.key.is_some() {
                            self.tr(
                                "钥匙有了，解压器还没拖进来",
                                "key received — still needs the package",
                            )
                            .to_string()
                        } else {
                            self.tr(
                                "把包、钥匙拖进来；zip / 7z / rar 改过后缀也认得",
                                "drop the package and key here; renamed zip / 7z / rar works too",
                            )
                            .to_string()
                        }
                    }
                };
                (first, second)
            }
        }
    }

    /// 点拖拽区或下面的链接都走这里；folder=true 表示选文件夹。
    fn pick(&mut self, which: Mode, folder: bool) {
        if matches!(self.phase, Phase::Running) {
            return;
        }
        let en = self.is_en();
        match which {
            Mode::Pack => {
                if folder {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title(if en {
                            "Choose the folder to pack"
                        } else {
                            "选择要打包的文件夹"
                        })
                        .pick_folder()
                    {
                        self.set_sources(vec![path]);
                    }
                } else if let Some(paths) = rfd::FileDialog::new()
                    .set_title(if en {
                        "Choose files to pack (multiple allowed)"
                    } else {
                        "选择要打包的文件（可多选）"
                    })
                    .pick_files()
                {
                    self.set_sources(paths);
                }
            }
            Mode::Unpack => {
                if let Some(files) = rfd::FileDialog::new()
                    .set_title(if en {
                        "Choose the package, the 1KB key, or a zip / 7z / rar"
                    } else {
                        "选择解压器、1KB 钥匙，或者 zip / 7z / rar"
                    })
                    .pick_files()
                {
                    self.accept(Mode::Unpack, files);
                }
            }
        }
    }

    fn pick_row(&mut self, ui: &mut egui::Ui, which: Mode) {
        let running = matches!(self.phase, Phase::Running);
        let tip = self.tr("打开系统文件选择器", "open the file picker");
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = S8;
            ui.add_enabled_ui(!running, |ui| {
                match which {
                    Mode::Pack => {
                        if ghost_button(ui, self.tr("选择文件", "choose files"), 28.0, tip).clicked() {
                            self.pick(Mode::Pack, false);
                        }
                        if ghost_button(ui, self.tr("选择文件夹", "choose folder"), 28.0, tip).clicked() {
                            self.pick(Mode::Pack, true);
                        }
                    }
                    Mode::Unpack => {
                        if ghost_button(
                            ui,
                            self.tr("选择解压器 + 钥匙", "choose package + key"),
                            28.0,
                            tip,
                        )
                        .clicked()
                        {
                            self.pick(Mode::Unpack, false);
                        }
                    }
                }
            });
        });
    }

    /// 还原时可选：一路解到底，把套娃拆干净
    fn deep_row(&mut self, ui: &mut egui::Ui) {
        let running = matches!(self.phase, Phase::Running);
        let title = self.tr("一路解到底（去掉套娃）", "Unpack all the way (nested)");
        let on_note = self.tr(
            "里面还套着 zip / 7z / rar / 包就继续解，每层要密码会单独问",
            "keeps going through nested zip / 7z / rar / packages; asks per layer",
        );
        let off_note = self.tr(
            "只解这一层，里面留着的包原样给你",
            "only this layer; nested packages are left as-is",
        );
        ui.add_space(S12);
        ui.add_enabled_ui(!running, |ui| {
            let on = self.auto_deep;
            let cb = ui.checkbox(&mut self.auto_deep, opt_text(title, on, true));
            focus_ring(ui, &cb);
            ui.horizontal(|ui| {
                ui.add_space(24.0);
                ui.label(
                    RichText::new(if self.auto_deep { on_note } else { off_note })
                        .size(F_CAPTION)
                        .color(MUTED),
                );
            });
        });
    }

    /// 还原时可选：解压成功后删除原文件
    fn delete_row(&mut self, ui: &mut egui::Ui) {
        let running = matches!(self.phase, Phase::Running);
        let title = self.tr("解压成功后删除原文件", "Delete source after unpacking");
        let note = self.tr(
            "压缩包和钥匙，不进回收站 · 会记住这次选择",
            "package and key, not to Trash · choice is remembered",
        );
        ui.add_space(S8);
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal(|ui| {
                let color = if self.delete_src { DANGER } else { TEXT };
                let label = RichText::new(title).size(F_BODY).color(color);
                let cb = ui.checkbox(&mut self.delete_src, label);
                focus_ring(ui, &cb);
                if cb.changed() {
                    self.prefs.delete_src = self.delete_src;
                    self.prefs.save();
                }
                ui.add_space(S4);
                ui.label(RichText::new(note).size(F_CAPTION).color(MUTED));
            });
        });
    }

    /// 密码本：平时把常用的几个密码存着，解包时自动挨个试
    fn pwbook_row(&mut self, ui: &mut egui::Ui) {
        let en = self.is_en();
        let count = Self::book_list(&self.pwbook_text).len();
        let title = if count > 0 {
            tfmt!(
                en,
                "密码本（{} 个，解包时自动试）",
                "Password book ({} saved, tried automatically)",
                count
            )
        } else {
            self.tr(
                "密码本（可放多个密码，解包时自动试）",
                "Password book (several passwords, tried automatically)",
            )
            .to_string()
        };
        let input_hint = self.tr(
            "一行一个密码；空行和 # 开头的行不算",
            "one per line; blank lines and # are ignored",
        );
        let warning = self.tr(
            "明文存着，别把网银、主邮箱这种密码写进来",
            "stored in plain text — don't put banking or email passwords here",
        );
        let path_note = tfmt!(en, "保存在 {}", "saved at {}", self.pwbook_path.display());
        ui.add_space(S8);
        let header = egui::CollapsingHeader::new(RichText::new(title).size(F_BODY).color(MUTED))
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(S8);
                let resp = ui.add(
                    egui::TextEdit::multiline(&mut self.pwbook_text)
                        .desired_rows(4)
                        .hint_text(input_hint)
                        .desired_width(f32::INFINITY),
                );
                focus_ring(ui, &resp);
                if resp.changed() {
                    self.save_pwbook();
                }
                ui.add_space(S8);
                ui.label(RichText::new(path_note).size(F_CAPTION).color(MUTED));
                ui.label(RichText::new(warning).size(F_CAPTION).color(MUTED));
            });
        focus_ring(ui, &header.header_response);
    }

    fn password_row(&mut self, ui: &mut egui::Ui, which: Mode) {
        let running = matches!(self.phase, Phase::Running);
        let en = self.is_en();
        let pw_label = self.tr("密码", "Password");
        match which {
            Mode::Pack => {
                let hint = if self.lock {
                    self.tr(
                        "留空 = 不加密码；填了 = 光有钥匙也打不开",
                        "empty = no password; set = key alone won't open",
                    )
                } else {
                    self.tr(
                        "留空 = 不加密；填了 = 双击后要输密码",
                        "empty = no encryption; set = asks on open",
                    )
                };
                ui.horizontal(|ui| {
                    let tint = if self.lock { ACCENT } else { MUTED };
                    ui.label(RichText::new(pw_label).size(F_CAPTION).color(tint));
                    ui.add_enabled_ui(!running, |ui| {
                        field_edit_tinted(
                            ui,
                            &mut self.pack_pw,
                            hint,
                            true,
                            self.lock.then_some(ACCENT),
                        );
                    });
                });
                if !self.lock && !self.pack_pw.is_empty() {
                    ui.add_space(S4);
                    ui.label(
                        RichText::new(self.tr(
                            "✓ 这个包会被加密，打开时必须输入密码",
                            "✓ This package is encrypted; the password is required to open it",
                        ))
                        .size(F_CAPTION)
                        .color(ACCENT),
                    );
                }
            }
            Mode::Unpack => {
                // 旧格式（zip / 7z / rar）：密码框常驻，填了就按有密码解
                if let Some(kind) = self.legacy {
                    let hint = tfmt!(
                        en,
                        "留空 = 不需要密码；{} 有密码就填这里",
                        "empty = no password; put the {} password here",
                        kind.name()
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(pw_label).size(F_CAPTION).color(MUTED));
                        ui.add_enabled_ui(!running, |ui| {
                            field_edit(ui, &mut self.unpack_pw, &hint, true);
                        });
                    });
                    let note = if en {
                        format!(
                            "{} format · {}. The slowness comes from the algorithm, not pakgate.",
                            kind.name(),
                            kind.speed_hint_en()
                        )
                    } else {
                        format!(
                            "{} 格式，{}。{}",
                            kind.name(),
                            kind.speed_hint(),
                            kind.why_slow()
                        )
                    };
                    ui.add_space(S4);
                    ui.label(RichText::new(note).size(F_CAPTION).color(MUTED));
                    return;
                }
                // 不上锁的包：没密码就直接解，有密码就显示密码框
                let plain_pw_hint = self.tr(
                    "这个包有密码，必须输入才能打开",
                    "this package is password-protected",
                );
                let key_pw_hint = self.tr(
                    "这把钥匙带了密码",
                    "this key is password-protected",
                );
                if let Some(info) = self.engine.as_ref().and_then(|p| ops::sfx_info(p)) {
                    if !info.locked {
                        if !info.password {
                            return;
                        }
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(pw_label).size(F_CAPTION).color(ACCENT));
                            ui.add_enabled_ui(!running, |ui| {
                                field_edit(ui, &mut self.unpack_pw, plain_pw_hint, true);
                            });
                        });
                        return;
                    }
                }
                if self.key.is_none() {
                    return;
                }
                if !self.key_needs_password {
                    ui.label(
                        RichText::new(self.tr("✓ 这把钥匙没有密码", "✓ this key has no password"))
                            .size(F_CAPTION)
                            .color(MUTED),
                    );
                    return;
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new(pw_label).size(F_CAPTION).color(ACCENT));
                    ui.add_enabled_ui(!running, |ui| {
                        field_edit(ui, &mut self.unpack_pw, key_pw_hint, true);
                    });
                });
            }
        }
    }

    /// 打包时可选：把门做成双击可开的自解压 exe
    fn sfx_row(&mut self, ui: &mut egui::Ui) {
        let running = matches!(self.phase, Phase::Running);
        let lock_title = self.tr("上锁（门 + 1KB 钥匙）", "Lock (door + 1KB key)");
        let lock_on_note = self.tr(
            "没有钥匙打不开，可以再设密码",
            "no key, no opening; password optional",
        );
        let lock_off_note = self.tr(
            "双击即开，不需要钥匙，适合直接发给别人",
            "double-click to open; no key needed — handy for sharing",
        );
        let sfx_title = self.tr(
            "做成双击可开的门（自解压 exe）",
            "Self-opening door (.exe launcher)",
        );
        let sfx_on_note = self.tr("会多带约 4 MB 启动器", "adds a ~4 MB launcher");
        let sfx_off_note = self.tr(
            "普通数据门，需要用本程序打开",
            "plain data — open it with pakgate",
        );
        ui.add_space(S12);
        ui.add_enabled_ui(!running, |ui| {
            let lock_on = self.lock;
            let cb = ui.checkbox(&mut self.lock, opt_text(lock_title, lock_on, true));
            focus_ring(ui, &cb);
            ui.horizontal(|ui| {
                ui.add_space(24.0);
                ui.label(
                    RichText::new(if self.lock { lock_on_note } else { lock_off_note })
                        .size(F_CAPTION)
                        .color(MUTED),
                );
            });
            if self.lock {
                ui.add_space(S8);
                let sfx_on = self.sfx;
                let cb = ui.checkbox(&mut self.sfx, opt_text(sfx_title, sfx_on, true));
                focus_ring(ui, &cb);
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    ui.label(
                        RichText::new(if self.sfx { sfx_on_note } else { sfx_off_note })
                            .size(F_CAPTION)
                            .color(MUTED),
                    );
                });
            }
        });
    }

    fn action_button(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, which: Mode, width: f32) {
        let running = matches!(self.phase, Phase::Running);
        let has_book = !Self::book_list(&self.pwbook_text).is_empty();
        let password_ok = match which {
            Mode::Pack => true,
            Mode::Unpack => !self.key_needs_password || (!self.unpack_pw.is_empty() || has_book),
        };
        let ready = match which {
            Mode::Pack => !self.srcs.is_empty(),
            Mode::Unpack => {
                let info = self.engine.as_ref().and_then(|p| ops::sfx_info(p));
                let unlocked = self.legacy.is_some()
                    || matches!(info.as_ref(), Some(i) if !i.locked);
                // 不上锁但设了密码的包：必须填密码才能开始
                let plain_needs_password = self.legacy.is_none()
                    && matches!(info.as_ref(), Some(i) if !i.locked && i.password);
                self.engine.is_some()
                    && (unlocked || self.key.is_some())
                    && (unlocked || password_ok)
                    && (!plain_needs_password || (!self.unpack_pw.is_empty() || has_book))
            }
        };
        let enabled = ready && !running;
        let busy = running && self.job == Some(which);
        let label = if busy {
            self.tr("处理中…", "Working…")
        } else {
            match which {
                Mode::Pack => self.tr("关！", "SHUT!"),
                Mode::Unpack => self.tr("开！", "OPEN!"),
            }
        };
        // 大字主按钮自己画：egui 的 Button 会让文字跟着父布局对齐，
        // 单开门那一栏是靠左布局，字会被挤到左边、下缘还会切掉。
        // 0.1.6：实心品牌绿 + 五种状态（默认/悬停/按下/禁用/键盘焦点）+ 结果副文案。
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 64.0), egui::Sense::click());
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let (fill, stroke, color, size, sub_color) = if busy {
            (
                SURFACE,
                egui::Stroke::new(1.0_f32, BORDER),
                TEXT,
                18.0,
                MUTED,
            )
        } else if enabled {
            (
                if pressed {
                    ACCENT_PRESSED
                } else if hovered {
                    ACCENT_HOVER
                } else {
                    ACCENT
                },
                egui::Stroke::new(1.0_f32, egui::Color32::TRANSPARENT),
                ON_ACCENT,
                F_HERO,
                Color32::from_rgb(6, 62, 38),
            )
        } else {
            (
                SURFACE,
                egui::Stroke::new(1.0_f32, BORDER),
                DISABLED_TEXT,
                F_HERO,
                MUTED,
            )
        };
        let painter = ui.painter();
        painter.rect(rect, RADIUS, fill, stroke);
        let sub = if busy {
            self.tr("正在处理，完成后会显示结果", "working — the result appears here")
        } else if ready {
            match which {
                Mode::Pack => self.tr(
                    "打包 · 把选中的内容封成一扇门",
                    "Pack · seal the selection into a door",
                ),
                Mode::Unpack => self.tr(
                    "还原 · 把门打开，取回里面的内容",
                    "Unpack · open the door and get the contents back",
                ),
            }
        } else {
            match which {
                Mode::Pack => self.tr(
                    "先把文件或文件夹拖进上面的框里",
                    "drop files or folders into the box above first",
                ),
                Mode::Unpack => self.tr(
                    "先把包和钥匙拖进上面的框里",
                    "drop the package and key into the box above first",
                ),
            }
        };
        painter.text(
            rect.center() - egui::vec2(0.0, 10.0),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(size),
            color,
        );
        painter.text(
            rect.center() + egui::vec2(0.0, 20.0),
            egui::Align2::CENTER_CENTER,
            sub,
            egui::FontId::proportional(F_CAPTION),
            sub_color,
        );
        if resp.has_focus() {
            painter.rect_stroke(
                rect.expand(2.0),
                egui::Rounding::same(RADIUS + 2.0),
                egui::Stroke::new(2.0_f32, FOCUS_RING),
            );
        }
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if !busy {
            let tip = if ready {
                match which {
                    Mode::Pack => self.tr(
                        "打包：把选中的内容封成一扇门",
                        "Pack: seal the selection into a door",
                    ),
                    Mode::Unpack => self.tr(
                        "还原：把门打开，取回里面的内容",
                        "Unpack: open the door and get the contents back",
                    ),
                }
            } else {
                sub
            };
            resp.clone().on_hover_text(tip);
        }
        if enabled && resp.clicked() {
            self.start(which, ctx);
        }
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 先置顶把窗口推到眼前，1.2 秒后放开，避免一直压着别的窗口
        if !self.topmost_released && ctx.input(|i| i.time) > 1.2 {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::Normal,
            ));
            self.topmost_released = true;
        }

        self.pump();

        // F5 或 Ctrl+R：随时可以推翻重来，不用退出程序
        let want_reset = ctx.input(|i| {
            i.key_pressed(egui::Key::F5) || (i.modifiers.command && i.key_pressed(egui::Key::R))
        });
        if want_reset {
            self.reset_all();
        }

        // 单开门：← → 在打包 / 还原之间翻面；正在输入密码时不抢方向键
        let flip_keys = ctx.input(|i| {
            !i.modifiers.alt
                && !i.modifiers.ctrl
                && !i.modifiers.shift
                && (i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowRight))
        });
        if flip_keys
            && !self.readonly
            && self.prefs.door == Door::Single
            && !ctx.wants_keyboard_input()
        {
            self.single_tab = match self.single_tab {
                Mode::Pack => Mode::Unpack,
                Mode::Unpack => Mode::Pack,
            };
        }

        // 跑动中让计时器自己走，别等进度回调才刷新
        if matches!(self.phase, Phase::Running) {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let paths: Vec<PathBuf> = dropped.into_iter().filter_map(|f| f.path).collect();
            if !paths.is_empty() {
                // 拖到哪一栏就算哪一栏；落在窗口外时按内容猜
                let hover = ctx.input(|i| i.pointer.hover_pos());
                let target = hover.and_then(|p| {
                    if self.unpack_rect.contains(p) {
                        Some(Mode::Unpack)
                    } else if self.pack_rect.contains(p) {
                        Some(Mode::Pack)
                    } else {
                        None
                    }
                });
                // 单开门只有一栏，落到窗口里就算当前那一栏；双开门按落点分
                let which = if self.readonly {
                    Mode::Unpack
                } else if self.prefs.door == Door::Single {
                    self.single_tab
                } else {
                    target.unwrap_or_else(|| {
                        if paths.iter().any(|p| p.is_dir()) {
                            Mode::Pack
                        } else {
                            Mode::Unpack
                        }
                    })
                };
                self.accept(which, paths);
            }
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(egui::Margin::same(24.0)),
            )
            .show(ctx, |ui| {
                // 内容多了（进度、密码框、产物详情）就出滚动条，别被窗口切掉
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.body(ui, ctx));
            });
    }
}
