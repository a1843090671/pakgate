use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::error::NegError;
use crate::ops;

const BG: Color32 = Color32::from_rgb(20, 20, 20);
const CARD: Color32 = Color32::from_rgb(28, 28, 28);
const CARD_HOT: Color32 = Color32::from_rgb(22, 42, 32);
const LINE: Color32 = Color32::from_rgb(58, 58, 58);
const ACCENT: Color32 = Color32::from_rgb(15, 220, 120);
const ON_ACCENT: Color32 = Color32::from_rgb(0, 48, 26);
const TEXT: Color32 = Color32::from_rgb(232, 232, 232);
const MUTED: Color32 = Color32::from_rgb(140, 140, 140);
const DANGER: Color32 = Color32::from_rgb(255, 96, 96);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Pack,
    Unpack,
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
    /// 拖进来的是旧格式（zip / 7z）时，走兼容解压
    legacy: Option<ops::LegacyKind>,
    key_needs_password: bool,
    key_is_dir: bool,
    /// 两栏各记各的密码，互不干扰
    pack_pw: String,
    unpack_pw: String,
    /// 上锁：产出「门 + 钥匙」；不上锁：产出双击即开的包
    lock: bool,
    sfx: bool,
    lz4: bool,
    /// 极速模式：分块 LZ4，压缩多线程、解压也能多线程
    fast: bool,
    /// zstd：体积更小，分块压缩/解压同样并行
    zstd: bool,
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
}

pub fn run(readonly: bool) -> Result<(), String> {
    // 完整版两栏要宽一些；只开门的那份一栏就够
    let (w, h, min_w, min_h) = if readonly {
        (640.0, 640.0, 520.0, 520.0)
    } else {
        (1000.0, 690.0, 880.0, 560.0)
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(if readonly {
                "打包酱 · 开门"
            } else {
                "打包酱"
            })
            .with_inner_size([w, h])
            .with_min_inner_size([min_w, min_h])
            .with_window_level(egui::WindowLevel::AlwaysOnTop),
        ..Default::default()
    };
    eframe::run_native(
        "pakgate",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, readonly)) as Box<dyn eframe::App>)),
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

/// 勾选项标题的配色：能用且已勾上给绿色，用不了给灰色，其余保持正常。
fn opt_text(text: &str, on: bool, usable: bool) -> RichText {
    let color = if !usable {
        MUTED
    } else if on {
        ACCENT
    } else {
        TEXT
    };
    RichText::new(text).size(12.0).color(color)
}

fn setup_theme(ctx: &egui::Context) {    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = BG;
    visuals.extreme_bg_color = CARD;
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(15, 220, 120, 90);

    let rounding = egui::Rounding::same(6.0);
    visuals.widgets.noninteractive.rounding = rounding;
    visuals.widgets.inactive.rounding = rounding;
    visuals.widgets.hovered.rounding = rounding;
    visuals.widgets.active.rounding = rounding;
    visuals.widgets.inactive.weak_bg_fill = CARD;
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 40, 40);
    visuals.widgets.active.weak_bg_fill = ACCENT;

    ctx.set_visuals(visuals);
}

/// 把用时写成人话：不到一分钟给到 0.1 秒，再长就换成「分 秒」。
fn format_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 60.0 {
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

impl App {
    /// 跑动中显示已经花了多久，结束后定格成总用时。
    fn time_text(&self) -> Option<String> {
        let d = match self.phase {
            Phase::Running => self.started.map(|t| t.elapsed())?,
            Phase::Done | Phase::Failed => self.elapsed?,
            Phase::Idle => return None,
        };
        Some(format_elapsed(d))
    }

    fn new(cc: &eframe::CreationContext<'_>, readonly: bool) -> Self {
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
            lz4: true,
            fast: true,
            zstd: false,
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
        };
        app.pwbook_saved = app.pwbook_text.clone();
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
        self.lz4 = true;
        self.fast = true;
        self.zstd = false;
        self.status = if was_running {
            "已重置（刚才那趟不再理会）".to_string()
        } else {
            "已重置".to_string()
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
                            format!("第 {layer} 层（{kind}）密码不对，再试一次")
                        } else {
                            format!("第 {layer} 层（{kind}）要密码")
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
                    self.status = "完成".to_string();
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
        let lz4 = self.lz4;
        let fast = self.fast;
        let zstd = self.zstd;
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
        self.status = "处理中…".to_string();
        self.detail.clear();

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
                    Err("还没有选择要打包的文件或文件夹".to_string())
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
                        lz4,
                        fast,
                        zstd,
                        &mut progress,
                    )
                        .map(|info| {
                            let mut detail = format!(
                                "解压器  {}\n{}",
                                info.engine.display(),
                                ops::human_size(info.size)
                            );
                            if info.is_dir {
                                detail.push_str(&format!(
                                    "（{} 个文件 / {} 个目录）",
                                    info.files, info.dirs
                                ));
                            }
                            if info.is_sfx {
                                detail.push_str(if info.locked {
                                    "\n双击它就能打开这扇门"
                                } else {
                                    "\n双击它就能还原，不需要钥匙"
                                });
                            }
                            if let Some(data) = &info.data_file {
                                detail.push_str(&format!(
                                    "\n\n数据文件  {}\n体积超过 {}，exe 只放启动器，两个文件要放在一起",
                                    data.display(),
                                    ops::human_size(ops::MAX_SFX_SELF)
                                ));
                            }
                            if info.is_lz4 {
                                detail.push_str(&format!(
                                    "\n明文 {} → 门内 {}",
                                    ops::human_size(info.plain_size),
                                    ops::human_size(info.size)
                                ));
                            }
                            if let Some(key_path) = &info.key_file {
                                detail.push_str(&format!(
                                    "\n\n钥匙    {}\n1,024 字节{}",
                                    key_path.display(),
                                    if info.password { "（密码保护）" } else { "" }
                                ));
                            }
                            detail
                        })
                        .map_err(|e| e.message())
                },
                Mode::Unpack => {
                    (|| -> Result<String, String> {
                        let engine = engine.ok_or("需要同时提供解压器和 1KB 钥匙".to_string())?;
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
                                    .map(|info| (info, format!("\n{}", kind.why_slow())))
                            } else if unlocked {
                                ops::unpack_plain(&engine, &out, pw, &mut progress)
                                    .map(|info| (info, String::new()))
                            } else if let Some(key) = key.as_ref() {
                                ops::unpack(&engine, key, &out, pw, &mut progress)
                                    .map(|info| (info, "\n完整性校验通过".to_string()))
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
                                    return Err(format!(
                                        "密码都不对：密码框加密码本一共试了 {} 个",
                                        tried
                                    ));
                                }
                                return Err(last
                                    .map(|e| e.message())
                                    .unwrap_or_else(|| "打不开这个文件".to_string()));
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
                                deep_note =
                                    format!("\n里面还套了 {} 层，已经一路解到底", nested.layers);
                            }
                        }
                        let text = if info.out.is_dir() {
                            format!(
                                "已还原到文件夹  {}\n{} 个文件 / {} 个目录{}{}",
                                info.out.display(),
                                files,
                                dirs,
                                note,
                                deep_note
                            )
                        } else {
                            format!(
                                "已还原到文件  {}\n完整性校验通过{}",
                                info.out.display(),
                                deep_note
                            )
                        };
                        Ok(text)
                    })()
                }
            };

            let _ = tx.send(Msg::Finished(result));
            gui_ctx.request_repaint();
        });
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("打包酱").size(22.0).strong().color(TEXT));
            ui.label(
                RichText::new("pakgate")
                    .size(11.0)
                    .color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("解压快 · 不追压缩率")
                        .size(11.0)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(2.0);
        let subtitle = if self.self_is_sfx {
            if self.self_locked {
                "你打开的是门本身。把 1KB 的钥匙拖到右边，门才会开。"
            } else {
                "你打开的是这个包本身。点右边「开始还原」就能取回内容。"
            }
        } else if self.readonly {
            "把门和 1KB 的钥匙拖进来。"
        } else {
            "左边打包，右边还原；文件拖到哪边就算哪边。"
        };
        ui.label(RichText::new(subtitle).size(12.5).color(MUTED));
        ui.add_space(12.0);

        if self.readonly {
            // 只读版只有还原，一栏就够
            self.unpack_rect = ui.available_rect_before_wrap();
            self.pack_rect = egui::Rect::NOTHING;
            self.unpack_column(ui);
        } else {
            ui.columns(2, |cols| {
                self.pack_rect = cols[0].max_rect();
                self.pack_column(&mut cols[0]);
                self.unpack_rect = cols[1].max_rect();
                self.unpack_column(&mut cols[1]);
            });

            // 两个按钮放在同一行，左右对齐，各自对应上面那一栏
            ui.add_space(12.0);
            let gap = 20.0;
            let width = ((ui.available_width() - gap) / 2.0).max(120.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                self.action_button(ui, ctx, Mode::Pack, width);
                ui.add_space(gap);
                self.action_button(ui, ctx, Mode::Unpack, width);
            });
        }

        if self.readonly {
            ui.add_space(10.0);
            let width = ui.available_width();
            self.action_button(ui, ctx, Mode::Unpack, width);
        }

        ui.add_space(6.0);
        let running = matches!(self.phase, Phase::Running);
        if running || !matches!(self.phase, Phase::Idle) {
            ui.add_space(12.0);
            ui.add(
                egui::ProgressBar::new(self.progress)
                    .desired_height(8.0)
                    .fill(ACCENT)
                    .show_percentage()
                    .animate(running),
            );
        }
        if !self.status.is_empty() {
            ui.add_space(8.0);
            let color = match self.phase {
                Phase::Failed => DANGER,
                Phase::Done => ACCENT,
                _ => MUTED,
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status).size(13.0).strong().color(color));
                if let Some(text) = self.time_text() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(text).size(12.0).color(MUTED));
                    });
                }
            });
        }

        // 套娃里某一层要密码：就地弹一个输入框，不用重来
        let mut answer: Option<Option<String>> = None;
        if let Some(ask) = self.pending_ask.as_mut() {
            ui.add_space(10.0);
            let mut submit = false;
            let mut cancel = false;
            egui::Frame::none()
                .fill(CARD)
                .rounding(8.0)
                .inner_margin(egui::Margin::same(12.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("第 {} 层（{}）要密码", ask.layer, ask.kind))
                            .size(13.0)
                            .strong()
                            .color(ACCENT),
                    );
                    ui.add_space(6.0);
                    if ask.retry {
                        ui.label(
                            RichText::new("上一次给的密码不对，再试一次")
                                .size(11.5)
                                .color(DANGER),
                        );
                        ui.add_space(4.0);
                    }
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut ask.input)
                            .password(true)
                            .hint_text("输完按回车")
                            .desired_width(f32::INFINITY),
                    );
                    if !resp.has_focus() && ask.input.is_empty() {
                        resp.request_focus();
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let ok = !ask.input.is_empty();
                        let go = ui.add_enabled(
                            ok,
                            egui::Button::new(
                                RichText::new("解开这一层")
                                    .size(12.5)
                                    .color(if ok { ON_ACCENT } else { MUTED }),
                            )
                            .fill(if ok { ACCENT } else { CARD })
                            .min_size(Vec2::new(120.0, 28.0)),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("不问了").size(12.5).color(MUTED),
                                )
                                .fill(CARD)
                                .min_size(Vec2::new(76.0, 28.0)),
                            )
                            .clicked()
                        {
                            cancel = true;
                        }
                        if go.clicked()
                            || (ui.input(|i| i.key_pressed(egui::Key::Enter)) && !ask.input.is_empty())
                        {
                            submit = true;
                        }
                    });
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
                Some(_) => "正在解开下一层…".to_string(),
                None => "停下：里面的层不解了".to_string(),
            };
        }
        if !self.detail.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new(&self.detail).size(12.0).color(TEXT));
        }

        ui.add_space(16.0);
        let footer = "双击即开的包，对方不需要装任何东西；上锁的包丢了钥匙就打不开，这是设计。";
        ui.horizontal(|ui| {
            ui.label(RichText::new(footer).size(11.0).color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let hint = ui.add(
                    egui::Label::new(RichText::new("F5 重置").size(11.0).color(MUTED))
                        .sense(egui::Sense::click()),
                );
                if hint.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if hint.clicked() {
                    self.reset_all();
                }
            });
        });
    }

    fn section_header(&self, ui: &mut egui::Ui, title: &str, hint: &str) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).size(15.0).strong().color(TEXT));
            ui.add_space(6.0);
            ui.label(RichText::new(hint).size(11.0).color(MUTED));
        });
    }

    /// 左栏：打包
    fn pack_column(&mut self, ui: &mut egui::Ui) {
        self.section_header(ui, "打包", "文件 / 文件夹 → 解压器 + 钥匙");
        ui.add_space(8.0);
        self.drop_zone(ui, Mode::Pack);
        ui.add_space(6.0);
        self.pick_row(ui, Mode::Pack);
        ui.add_space(8.0);
        self.password_row(ui, Mode::Pack);
        self.sfx_row(ui);
    }

    /// 右栏：还原
    fn unpack_column(&mut self, ui: &mut egui::Ui) {
        self.section_header(ui, "还原", "解压器 + 钥匙 → 文件 / 文件夹");
        ui.add_space(8.0);
        self.drop_zone(ui, Mode::Unpack);
        ui.add_space(6.0);
        self.pick_row(ui, Mode::Unpack);
        ui.add_space(8.0);
        self.password_row(ui, Mode::Unpack);
        self.deep_row(ui);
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
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 118.0), egui::Sense::click());
        let (bg, border) = if hovered {
            (CARD_HOT, ACCENT)
        } else {
            (CARD, LINE)
        };
        ui.painter().rect_filled(rect, 10.0, bg);
        ui.painter()
            .rect_stroke(rect, 10.0, egui::Stroke::new(1.0_f32, border));

        let (line1, line2) = self.drop_text(which);
        let center = rect.center();
        ui.painter().text(
            center + Vec2::new(0.0, -14.0),
            egui::Align2::CENTER_CENTER,
            line1,
            egui::FontId::proportional(15.0),
            TEXT,
        );
        ui.painter().text(
            center + Vec2::new(0.0, 12.0),
            egui::Align2::CENTER_CENTER,
            line2,
            egui::FontId::proportional(12.0),
            MUTED,
        );

        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            self.pick(which, true);
        }
    }

    fn drop_text(&self, which: Mode) -> (String, String) {
        match which {
            Mode::Pack => {
                if self.srcs.is_empty() {
                    (
                        "把文件或文件夹拖到这里".to_string(),
                        "可以一次拖好几个，会打成一个包".to_string(),
                    )
                } else if self.srcs.len() == 1 {
                    let path = &self.srcs[0];
                    let name = if self.src_is_dir {
                        format!("{}/", file_name(path))
                    } else {
                        file_name(path)
                    };
                    let info = if self.src_is_dir {
                        format!(
                            "{} 个文件 · {}（点击可换）",
                            self.src_files,
                            ops::human_size(self.src_bytes)
                        )
                    } else {
                        format!("{}（点击可换）", ops::human_size(self.src_bytes))
                    };
                    (name, info)
                } else {
                    (
                        format!("已选 {} 项", self.srcs.len()),
                        format!(
                            "{} 个文件 · {}（点击可换）",
                            self.src_files,
                            ops::human_size(self.src_bytes)
                        ),
                    )
                }
            }
            Mode::Unpack => {
                let first = match &self.engine {
                    Some(path) => file_name(path),
                    None => "还缺解压器".to_string(),
                };
                // 旧格式：说明清楚，免得用户以为是我们慢
                if let Some(kind) = self.legacy {
                    return (
                        first,
                        format!("{} 格式 · {}", kind.name(), kind.speed_hint()),
                    );
                }
                let second = match (&self.engine, &self.key) {
                    (Some(_), Some(_)) => {
                        if self.key_is_dir {
                            "钥匙已就位，将还原成文件夹".to_string()
                        } else {
                            "钥匙已就位，可以还原".to_string()
                        }
                    }
                    (Some(_), None) => "还缺那把 1KB 的钥匙（.neg）".to_string(),
                    (None, Some(_)) => "钥匙有了，解压器还没拖进来".to_string(),
                    (None, None) => "把包、钥匙拖进来；zip / 7z 改过后缀也认得".to_string(),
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
        match which {
            Mode::Pack => {
                if folder {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title("选择要打包的文件夹")
                        .pick_folder()
                    {
                        self.set_sources(vec![path]);
                    }
                } else if let Some(paths) = rfd::FileDialog::new()
                    .set_title("选择要打包的文件（可多选）")
                    .pick_files()
                {
                    self.set_sources(paths);
                }
            }
            Mode::Unpack => {
                if let Some(files) = rfd::FileDialog::new()
                    .set_title("选择解压器、1KB 钥匙，或者 zip / 7z")
                    .pick_files()
                {
                    self.accept(Mode::Unpack, files);
                }
            }
        }
    }

    fn pick_row(&mut self, ui: &mut egui::Ui, which: Mode) {
        let running = matches!(self.phase, Phase::Running);
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!running, |ui| {
                match which {
                    Mode::Pack => {
                        if ui
                            .link(RichText::new("选择文件").size(12.0).color(MUTED))
                            .clicked()
                        {
                            self.pick(Mode::Pack, false);
                        }
                        if ui
                            .link(RichText::new("选择文件夹").size(12.0).color(MUTED))
                            .clicked()
                        {
                            self.pick(Mode::Pack, true);
                        }
                    }
                    Mode::Unpack => {
                        if ui
                            .link(RichText::new("选择解压器 + 钥匙").size(12.0).color(MUTED))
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
        ui.add_space(6.0);
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal(|ui| {
                let on = self.auto_deep;
                ui.checkbox(&mut self.auto_deep, opt_text("一路解到底（去掉套娃）", on, true));
                ui.label(
                    RichText::new(if self.auto_deep {
                        "里面还套着 zip / 7z / 包就继续解，每层要密码会单独问"
                    } else {
                        "只解这一层，里面留着的包原样给你"
                    })
                    .size(11.0)
                    .color(MUTED),
                );
            });
        });
    }

    /// 密码本：平时把常用的几个密码存着，解包时自动挨个试
    fn pwbook_row(&mut self, ui: &mut egui::Ui) {
        let count = Self::book_list(&self.pwbook_text).len();
        let title = if count > 0 {
            format!("密码本（{} 个，解包时自动试）", count)
        } else {
            "密码本（可放多个密码，解包时自动试）".to_string()
        };
        ui.add_space(4.0);
        egui::CollapsingHeader::new(RichText::new(title).size(12.5).color(MUTED))
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(4.0);
                let resp = ui.add(
                    egui::TextEdit::multiline(&mut self.pwbook_text)
                        .desired_rows(4)
                        .hint_text("一行一个密码；空行和 # 开头的行不算")
                        .desired_width(f32::INFINITY),
                );
                if resp.changed() {
                    self.save_pwbook();
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("保存在 {}", self.pwbook_path.display()))
                        .size(10.5)
                        .color(MUTED),
                );
                ui.label(
                    RichText::new("明文存着，别把网银、主邮箱这种密码写进来")
                        .size(10.5)
                        .color(MUTED),
                );
            });
    }

    fn password_row(&mut self, ui: &mut egui::Ui, which: Mode) {
        let running = matches!(self.phase, Phase::Running);
        match which {
            Mode::Pack => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("密码").size(12.0).color(MUTED));
                    ui.add_enabled(
                        !running,
                        egui::TextEdit::singleline(&mut self.pack_pw)
                            .password(true)
                            .hint_text(if self.lock {
                                "留空 = 不加密码；填了 = 光有钥匙也打不开"
                            } else {
                                "留空 = 不加密；填了 = 双击后要输密码"
                            })
                            .desired_width(f32::INFINITY),
                    );
                });
                if !self.lock && !self.pack_pw.is_empty() {
                    ui.label(
                        RichText::new("这个包会被加密，打开时必须输入密码")
                            .size(11.0)
                            .color(ACCENT),
                    );
                }
            }
            Mode::Unpack => {
                // 旧格式（zip / 7z）：密码框常驻，填了就按有密码解
                if let Some(kind) = self.legacy {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("密码").size(12.0).color(MUTED));
                        ui.add_enabled(
                            !running,
                            egui::TextEdit::singleline(&mut self.unpack_pw)
                                .password(true)
                                .hint_text(format!(
                                    "留空 = 不需要密码；{} 有密码就填这里",
                                    kind.name()
                                ))
                                .desired_width(f32::INFINITY),
                        );
                    });
                    ui.label(
                        RichText::new(format!(
                            "{} 格式，{}。{}",
                            kind.name(),
                            kind.speed_hint(),
                            kind.why_slow()
                        ))
                        .size(11.0)
                        .color(MUTED),
                    );
                    return;
                }
                // 不上锁的包：没密码就直接解，有密码就显示密码框
                if let Some(info) = self.engine.as_ref().and_then(|p| ops::sfx_info(p)) {
                    if !info.locked {
                        if !info.password {
                            return;
                        }
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("密码").size(12.0).color(ACCENT));
                            ui.add_enabled(
                                !running,
                                egui::TextEdit::singleline(&mut self.unpack_pw)
                                    .password(true)
                                    .hint_text("这个包有密码，必须输入才能打开")
                                    .desired_width(f32::INFINITY),
                            );
                        });
                        return;
                    }
                }
                if self.key.is_none() {
                    return;
                }
                if !self.key_needs_password {
                    ui.label(
                        RichText::new("这把钥匙没有密码")
                            .size(11.5)
                            .color(MUTED),
                    );
                    return;
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("密码").size(12.0).color(ACCENT));
                    ui.add_enabled(
                        !running,
                        egui::TextEdit::singleline(&mut self.unpack_pw)
                            .password(true)
                            .hint_text("这把钥匙带了密码")
                            .desired_width(f32::INFINITY),
                    );
                });
            }
        }
    }

    /// 打包时可选：把门做成双击可开的自解压 exe
    fn sfx_row(&mut self, ui: &mut egui::Ui) {
        let running = matches!(self.phase, Phase::Running);
        ui.add_space(6.0);
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal(|ui| {
                let lock_on = self.lock;
                ui.checkbox(&mut self.lock, opt_text("上锁（门 + 1KB 钥匙）", lock_on, true));
                ui.label(
                    RichText::new(if self.lock {
                        "没有钥匙打不开，可以再设密码"
                    } else {
                        "双击即开，不需要钥匙，适合直接发给别人"
                    })
                    .size(11.0)
                    .color(MUTED),
                );
            });
            if self.lock {
                ui.horizontal(|ui| {
                    let sfx_on = self.sfx;
                    ui.checkbox(&mut self.sfx, opt_text("做成双击可开的门（自解压 exe）", sfx_on, true));
                    ui.label(
                        RichText::new(if self.sfx {
                            "会多带约 4 MB 启动器"
                        } else {
                            "普通数据门，需要用本程序打开"
                        })
                        .size(11.0)
                        .color(MUTED),
                    );
                });
            }
            ui.horizontal(|ui| {
                // 标题后面挂当前生效的算法，勾来勾去时一眼能看出在用哪个
                let algo = if !self.lz4 {
                    ""
                } else if self.zstd {
                    "（zstd）"
                } else if self.fast {
                    "（LZ4 分块）"
                } else {
                    "（LZ4）"
                };
                let lz4_on = self.lz4;
                ui.checkbox(
                    &mut self.lz4,
                    opt_text(&format!("压缩内容{algo}"), lz4_on, true),
                );
                ui.label(
                    RichText::new(if !self.lz4 {
                        "不压缩，体积与本体等大"
                    } else if self.zstd {
                        "zstd：体积更小，压得慢一些"
                    } else {
                        "解压快，压缩率一般；已压缩的资源几乎没收益"
                    })
                    .size(11.0)
                    .color(MUTED),
                );
            });
            ui.horizontal(|ui| {
                let fast_ok = self.lz4 && !self.zstd;
                let fast_on = self.fast;
                ui.add_enabled(
                    !running && fast_ok,
                    egui::Checkbox::new(&mut self.fast, opt_text("极速模式", fast_on, fast_ok)),
                );
                ui.label(
                    RichText::new(if !self.lz4 {
                        "要先勾上「压缩内容」才能用"
                    } else if self.zstd {
                        "zstd 本身就是分块并行，这项不再生效"
                    } else {
                        "分块压缩：压和解都用满 CPU，接近硬盘上限"
                    })
                    .size(11.0)
                    .color(if self.fast && self.lz4 && !self.zstd { ACCENT } else { MUTED }),
                );
            });
            ui.horizontal(|ui| {
                let zstd_ok = self.lz4;
                let zstd_on = self.zstd;
                ui.add_enabled(
                    !running && zstd_ok,
                    egui::Checkbox::new(&mut self.zstd, opt_text("zstd（体积更小）", zstd_on, zstd_ok)),
                );
                ui.label(
                    RichText::new(if !self.lz4 {
                        "要先勾上「压缩内容」才能用"
                    } else if self.zstd {
                        "体积再小两三成，压得慢一些；已压缩的资源收益很小"
                    } else {
                        "勾上后改用 zstd，体积能再小 20-30%"
                    })
                    .size(11.0)
                    .color(if self.zstd && self.lz4 { ACCENT } else { MUTED }),
                );
            });
        });
    }

    fn action_button(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, which: Mode, width: f32) {
        let running = matches!(self.phase, Phase::Running);
        let password_ok = match which {
            Mode::Pack => true,
            Mode::Unpack => !self.key_needs_password || !self.unpack_pw.is_empty(),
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
                    && (!plain_needs_password || !self.unpack_pw.is_empty())
            }
        };
        let enabled = ready && !running;
        let label = if running && self.job == Some(which) {
            "处理中…"
        } else {
            match which {
                Mode::Pack => "开始打包",
                Mode::Unpack => "开始还原",
            }
        };
        let button = egui::Button::new(
            RichText::new(label)
                .size(15.0)
                .strong()
                .color(if enabled { ON_ACCENT } else { MUTED }),
        )
        .fill(if enabled { ACCENT } else { CARD })
        .min_size(Vec2::new(width, 40.0));
        if ui.add_enabled(enabled, button).clicked() {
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
                let which = target.unwrap_or_else(|| {
                    if paths.iter().any(|p| p.is_dir()) {
                        Mode::Pack
                    } else {
                        Mode::Unpack
                    }
                });
                self.accept(which, paths);
            }
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(egui::Margin::same(24.0)),
            )
            .show(ctx, |ui| self.body(ui, ctx));
    }
}
