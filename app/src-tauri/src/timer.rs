//! 番茄计时：状态机放在后端，窗口（主窗口、迷你窗口）只是视图。
//! 后台线程负责到点结束、落盘、写回番茄记录，所以主窗口关掉计时也照常走。
//! 状态每次变化都写 timer.json（先写临时文件再改名），重启后恢复。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::mcp;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TaskRef {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub block_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Paused,
    Finished,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TimerState {
    pub task: TaskRef,
    pub planned_ms: i64,
    pub started_at: i64,
    pub paused_total: i64,
    pub paused_at: Option<i64>,
    pub status: Status,
    pub actual_ms: i64,
    pub completed: bool,
    pub ended_at: i64,
    pub written: bool,
    pub session_id: Option<String>,
    pub duration: Option<u32>,
    /// work（番茄）| shortBreak | longBreak（休息）。旧的 timer.json 没有这一项，按番茄处理
    #[serde(default = "default_kind")]
    pub kind: String,
    /// 专注结束后持续等待用户填备注，只有保存或点击跳过才写记录
    #[serde(default)]
    pub awaiting_note: bool,
    #[serde(default)]
    pub note: String,
    /// 写记录用的内核端口
    pub port: u16,
    /// 上一个专注的计划时长（毫秒）：休息结束后用它当接续番茄的默认时长
    #[serde(default)]
    pub work_ms: Option<i64>,
    /// 循环模式：这一轮里已经完成的番茄数，决定第几个番茄之后接长休息。手动开始新番茄时清零
    #[serde(default)]
    pub cycle_count: u32,
    /// 以下两项只在内存里，不落盘
    #[serde(default)]
    pub writing: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// 是否是程序重启后从文件恢复的（只在内存里，供界面提示）
    #[serde(default)]
    pub recovered: bool,
}

fn default_kind() -> String {
    "work".to_string()
}

/// 循环模式设置（存在 config.json 里，后台线程每 250ms 读一次）。
/// 开启后：番茄自然到点并写入记录后，自动按下面的时长进入休息；休息走完后自动开始下一个番茄。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CycleCfg {
    pub enabled: bool,
    /// 短休息分钟数
    pub short_min: f64,
    /// 长休息分钟数
    pub long_min: f64,
    /// 每完成几个番茄接一次长休息（和原版插件的“长休息间隔”一致，默认 4）
    pub long_every: u32,
}

impl Default for CycleCfg {
    fn default() -> Self {
        CycleCfg { enabled: false, short_min: 5.0, long_min: 15.0, long_every: 4 }
    }
}

impl CycleCfg {
    pub fn validate(&self) -> Result<(), String> {
        if !(self.short_min > 0.0 && self.short_min <= 1440.0) || !(self.long_min > 0.0 && self.long_min <= 1440.0) {
            return Err("循环模式的休息时长需为 0 到 1440 分钟".to_string());
        }
        if self.long_every < 1 || self.long_every > 99 {
            return Err("长休息间隔需为 1 到 99 个番茄".to_string());
        }
        Ok(())
    }
}

/// 开一个新的计时状态：几处入口（手动开始、手动休息、接续、循环）共用，免得字段漏填。
fn fresh_state(task: TaskRef, planned_ms: i64, kind: &str, port: u16, work_ms: i64, cycle_count: u32, now: i64) -> TimerState {
    TimerState {
        task,
        planned_ms,
        started_at: now,
        paused_total: 0,
        paused_at: None,
        status: Status::Running,
        actual_ms: 0,
        completed: false,
        ended_at: 0,
        written: false,
        session_id: None,
        duration: None,
        kind: kind.to_string(),
        awaiting_note: false,
        note: String::new(),
        port,
        work_ms: Some(work_ms),
        cycle_count,
        writing: false,
        error: None,
        recovered: false,
    }
}

/// 循环模式的下一步：只有“自然到点、记录已写入、没有待处理的事”才自动接下去。
/// - 提前点“结束”的番茄不会自动接（用户主动停了，循环就断开）
/// - 程序重启后恢复出来的已结束状态不会自动接（`recovered`），免得开机就自己开始计时
/// - 写入失败时等重试成功后再接，记录不能丢
fn loop_next(prev: &TimerState, cfg: &CycleCfg, now: i64) -> Option<TimerState> {
    if !cfg.enabled
        || prev.status != Status::Finished
        || !prev.written
        || !prev.completed
        || prev.writing
        || prev.awaiting_note
        || prev.error.is_some()
        || prev.recovered
    {
        return None;
    }
    let work_ms = prev.work_ms.unwrap_or(25 * 60_000);
    let every = cfg.long_every.max(1);
    if prev.kind == "work" {
        let count = prev.cycle_count + 1;
        let long = count % every == 0;
        let minutes = if long { cfg.long_min } else { cfg.short_min };
        let minutes = if minutes > 0.0 { minutes } else if long { 15.0 } else { 5.0 };
        let planned = (minutes * 60000.0).round() as i64;
        let kind = if long { "longBreak" } else { "shortBreak" };
        Some(fresh_state(prev.task.clone(), planned, kind, prev.port, work_ms, count, now))
    } else {
        Some(fresh_state(prev.task.clone(), work_ms, "work", prev.port, work_ms, prev.cycle_count, now))
    }
}

/// 记录写入失败后的自动重试间隔
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

pub type Shared = Arc<Mutex<Option<TimerState>>>;

pub struct TimerHandle(pub Shared);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn elapsed_ms(s: &TimerState, now: i64) -> i64 {
    now - s.started_at - s.paused_total - s.paused_at.map(|p| now - p).unwrap_or(0)
}

fn timer_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(crate::config_dir(app)?.join("timer.json"))
}

fn persist(app: &AppHandle, s: &TimerState) -> Result<(), String> {
    let mut c = s.clone();
    c.writing = false;
    c.error = None;
    c.recovered = false;
    let path = timer_path(app)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string(&c).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

fn remove_file(app: &AppHandle) -> Result<(), String> {
    let path = timer_path(app)?;
    match fs::remove_file(&path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn notify(app: &AppHandle) {
    let _ = app.emit("timer-changed", ());
}

/// 把“已结束但还没写入”的计时写成番茄记录。同一时刻只会有一个写入在进行。
fn spawn_write(app: AppHandle, shared: Shared) {
    std::thread::spawn(move || {
        let snap = {
            let mut g = shared.lock().unwrap();
            match g.as_mut() {
                Some(s) if s.status == Status::Finished && !s.written && !s.writing && !s.awaiting_note => {
                    s.writing = true;
                    s.error = None;
                    s.clone()
                }
                _ => return,
            }
        };
        notify(&app);
        // 同步进行中时稍等，避免和同步的 checkout 抢同一批文件
        crate::sync::wait_write_slot(Duration::from_secs(60));
        crate::sync::begin_write();
        let result = mcp::record_focus(
            snap.port,
            &snap.task.id,
            &snap.task.title,
            snap.started_at,
            snap.ended_at,
            snap.actual_ms,
            snap.planned_ms as f64 / 60000.0,
            snap.completed,
            &snap.kind,
            &snap.note,
        );
        crate::sync::end_write();
        {
            let mut g = shared.lock().unwrap();
            if let Some(s) = g.as_mut() {
                s.writing = false;
                match result {
                    Ok(v) => {
                        s.written = true;
                        s.error = None;
                        s.session_id = v["id"].as_str().map(|x| x.to_string());
                        s.duration = v["duration"].as_u64().map(|x| x as u32);
                        let _ = persist(&app, s);
                    }
                    Err(e) => s.error = Some(e),
                }
            }
        }
        notify(&app);
    });
}

/// 启动时调用：读回上次的计时，启动后台线程。
pub fn init(app: &mut tauri::App) -> Result<(), String> {
    let handle = app.handle().clone();
    let shared: Shared = Arc::new(Mutex::new(None));
    let mut recovery_error = None;
    if let Ok(path) = timer_path(&handle) {
        if let Ok(text) = fs::read_to_string(&path) {
            match serde_json::from_str::<TimerState>(&text) {
                Ok(mut s) => {
                    s.writing = false;
                    s.error = None;
                    s.recovered = true;
                    *shared.lock().unwrap() = Some(s);
                }
                Err(e) => {
                    let _ = fs::rename(&path, path.with_extension("json.corrupt"));
                    recovery_error = Some(format!("上次的计时状态文件损坏，已改名保留为 timer.json.corrupt：{e}"));
                }
            }
        }
    }
    app.manage(TimerHandle(shared.clone()));
    if let Some(e) = recovery_error {
        eprintln!("{e}");
    }

    // 恢复时补写已提交但未写入的记录；等待备注的状态继续等待用户操作
    spawn_write(handle.clone(), shared.clone());

    // 到点检测线程；写入失败（比如内核没开）后每隔一段时间自动重试，内核一起来记录就补上
    std::thread::spawn(move || {
        let mut last_try = std::time::Instant::now();
        loop {
        std::thread::sleep(Duration::from_millis(250));
        let retry_due = {
            let g = shared.lock().unwrap();
            g.as_ref().map_or(false, |s| {
                s.status == Status::Finished && !s.written && !s.writing && s.error.is_some()
            })
        };
        if retry_due && last_try.elapsed() >= RETRY_INTERVAL {
            last_try = std::time::Instant::now();
            spawn_write(handle.clone(), shared.clone());
        }
        // 每 250ms 读一次 config：循环模式、强制模式都靠它
        let config = crate::read_config(&handle);
        let finished = {
            let mut g = shared.lock().unwrap();
            match g.as_mut() {
                Some(s) if s.status == Status::Running && elapsed_ms(s, now_ms()) >= s.planned_ms => {
                    // 结束时刻按“起点 + 暂停总时长 + 计划时长”算，电脑休眠后才检测到也不会偏
                    s.status = Status::Finished;
                    s.actual_ms = s.planned_ms;
                    s.completed = true;
                    s.ended_at = s.started_at + s.paused_total + s.planned_ms;
                    // 只有专注结束才问备注，休息不问；循环模式要无人值守地接下去，也不问（备注为空）
                    if s.kind == "work" && !config.cycle.enabled {
                        s.awaiting_note = true;
                    }
                    // 程序关闭期间就已经到点的计时（刚恢复出来就发现结束了）不算“刚刚结束”，
                    // 保持 recovered，循环模式就不会一开机自己开始下一段
                    if now_ms() - s.ended_at <= 30_000 {
                        s.recovered = false;
                    }
                    let _ = persist(&handle, s);
                    true
                }
                _ => false,
            }
        };
        if finished {
            remind(&handle);
            notify(&handle);
            last_try = std::time::Instant::now();
            spawn_write(handle.clone(), shared.clone());
        }
        // 循环模式：记录写入后自动进入下一段（番茄→休息→番茄…）。放在线程里，主窗口关掉也照常循环
        let advanced = {
            let mut g = shared.lock().unwrap();
            match g.as_ref().and_then(|s| loop_next(s, &config.cycle, now_ms())) {
                Some(next) => {
                    let _ = persist(&handle, &next);
                    *g = Some(next);
                    true
                }
                None => false,
            }
        };
        if advanced {
            notify(&handle);
        }
        // 强制模式：休息运行中且开关开着就盖满屏，条件不成立就收起来。
        let resting = {
            let g = shared.lock().unwrap();
            g.as_ref().map(|s| (s.kind.clone(), s.status == Status::Running))
        };
        let force = config.force_break;
        let want = resting.as_ref().map_or(false, |(kind, running)| {
            crate::force_break::break_wants_overlay(kind, *running, &force)
        });
        if want {
            crate::force_break::show(&handle, crate::force_break::Owner::Break);
        } else {
            crate::force_break::hide_if(&handle, crate::force_break::Owner::Break);
        }
        }
    });
    Ok(())
}

#[tauri::command]
pub fn timer_get(state: State<TimerHandle>) -> Option<TimerState> {
    state.0.lock().unwrap().clone()
}

#[tauri::command]
pub fn timer_start(
    app: AppHandle,
    state: State<TimerHandle>,
    task: TaskRef,
    minutes: f64,
    port: u16,
) -> Result<(), String> {
    if !(minutes > 0.0) {
        return Err("时长必须大于 0".to_string());
    }
    let mut g = state.0.lock().unwrap();
    if g.is_some() {
        return Err("已经有一个计时，请先结束并清除".to_string());
    }
    let started_at = now_ms();
    // 自由专注：没选任务时用合成的事件 ID，记录照常写进统计，只是不挂任何任务或块
    let mut task = task;
    if task.id.trim().is_empty() {
        task.id = format!("free_{started_at}");
        task.block_id = None;
        if task.title.trim().is_empty() {
            task.title = "番茄专注".to_string();
        }
    }
    let planned_ms = (minutes * 60000.0).round() as i64;
    let s = fresh_state(task, planned_ms, "work", port, planned_ms, 0, started_at);
    persist(&app, &s)?;
    *g = Some(s);
    drop(g);
    notify(&app);
    Ok(())
}

/// 番茄记录写入后，接着开始休息倒计时（短休息或长休息），休息记在同一个任务名下。
#[tauri::command]
pub fn timer_start_break(
    app: AppHandle,
    state: State<TimerHandle>,
    minutes: f64,
    long: bool,
    port: u16,
) -> Result<(), String> {
    if !(minutes > 0.0) {
        return Err("时长必须大于 0".to_string());
    }
    let mut g = state.0.lock().unwrap();
    let prev = match g.as_ref() {
        Some(s) if s.status == Status::Finished && s.written && s.kind == "work" => s.clone(),
        Some(_) => return Err("要等番茄计时结束并写入记录后才能开始休息".to_string()),
        None => return Err("没有刚完成的番茄".to_string()),
    };
    // 休息之后接续的番茄沿用这个时长；手动开休息不动循环计数
    let work_ms = prev.work_ms.unwrap_or(prev.planned_ms);
    let s = fresh_state(
        prev.task,
        (minutes * 60000.0).round() as i64,
        if long { "longBreak" } else { "shortBreak" },
        port,
        work_ms,
        prev.cycle_count,
        now_ms(),
    );
    persist(&app, &s)?;
    *g = Some(s);
    drop(g);
    notify(&app);
    Ok(())
}

/// 「接续下一个番茄」的计划时长。抽出成纯函数，方便单元测试覆盖各种分支。
/// 只有「休息已结束且记录已写入」才允许接续；时长优先用调用方给的分钟数，
/// 否则沿用上一个番茄的 `work_ms`，老版本状态里没有就退回 25 分钟。
fn plan_next_work(prev: &TimerState, minutes: Option<f64>) -> Result<i64, String> {
    if !(prev.status == Status::Finished && prev.written) || prev.kind == "work" {
        return Err("要等休息结束后才能接续下一个番茄".to_string());
    }
    Ok(match minutes {
        Some(m) if m > 0.0 => (m * 60000.0).round() as i64,
        _ => prev.work_ms.unwrap_or(25 * 60_000),
    })
}

/// 休息结束后一键接续下一个番茄：清掉已写入的休息状态，用同一个任务、上次的专注时长再开一个。
/// 迷你窗口里点一下就能连着做，不用回主窗口。
#[tauri::command]
pub fn timer_next_work(
    app: AppHandle,
    state: State<TimerHandle>,
    minutes: Option<f64>,
    port: u16,
) -> Result<(), String> {
    let mut g = state.0.lock().unwrap();
    let prev = match g.as_ref() {
        Some(s) => s.clone(),
        None => return Err("没有刚结束的休息".to_string()),
    };
    let planned_ms = plan_next_work(&prev, minutes)?;
    let s = fresh_state(prev.task, planned_ms, "work", port, planned_ms, prev.cycle_count, now_ms());
    persist(&app, &s)?;
    *g = Some(s);
    drop(g);
    notify(&app);
    Ok(())
}

#[tauri::command]
pub fn timer_toggle_pause(app: AppHandle, state: State<TimerHandle>) -> Result<(), String> {
    let mut g = state.0.lock().unwrap();
    let s = g.as_mut().ok_or("没有正在进行的计时")?;
    let now = now_ms();
    match s.status {
        Status::Running => {
            s.paused_at = Some(now);
            s.status = Status::Paused;
        }
        Status::Paused => {
            s.paused_total += now - s.paused_at.unwrap_or(now);
            s.paused_at = None;
            s.status = Status::Running;
        }
        Status::Finished => return Err("计时已经结束".to_string()),
    }
    persist(&app, s)?;
    drop(g);
    notify(&app);
    Ok(())
}

#[tauri::command]
pub fn timer_end(app: AppHandle, state: State<TimerHandle>) -> Result<(), String> {
    {
        let mut g = state.0.lock().unwrap();
        let s = g.as_mut().ok_or("没有正在进行的计时")?;
        if s.status == Status::Finished {
            return Err("计时已经结束".to_string());
        }
        // 休息提前结束不记录（和原版一样，只记录完整休息），直接清掉
        if s.kind != "work" {
            remove_file(&app)?;
            *g = None;
            drop(g);
            notify(&app);
            return Ok(());
        }
        let now = now_ms();
        s.ended_at = now;
        s.actual_ms = elapsed_ms(s, now).clamp(0, s.planned_ms);
        s.completed = false;
        s.paused_at = None;
        s.status = Status::Finished;
        s.awaiting_note = true;
        persist(&app, s)?;
    }
    notify(&app);
    Ok(())
}

/// 提交备注并写入记录；传空字符串就是“跳过”。
#[tauri::command]
pub fn timer_submit_note(app: AppHandle, state: State<TimerHandle>, note: String) -> Result<(), String> {
    {
        let mut g = state.0.lock().unwrap();
        let s = g.as_mut().ok_or("没有计时")?;
        if s.status != Status::Finished || s.written {
            return Err("没有需要备注的记录".to_string());
        }
        s.note = note.trim().to_string();
        s.awaiting_note = false;
        persist(&app, s)?;
    }
    notify(&app);
    spawn_write(app, state.0.clone());
    Ok(())
}

#[tauri::command]
pub fn timer_retry(app: AppHandle, state: State<TimerHandle>, port: u16) -> Result<(), String> {
    {
        let mut g = state.0.lock().unwrap();
        let s = g.as_mut().ok_or("没有计时")?;
        if s.status != Status::Finished || s.written {
            return Err("没有需要写入的记录".to_string());
        }
        s.port = port;
    }
    spawn_write(app, state.0.clone());
    Ok(())
}

/// 记录已写入后清除计时。
#[tauri::command]
pub fn timer_clear(app: AppHandle, state: State<TimerHandle>) -> Result<(), String> {
    let mut g = state.0.lock().unwrap();
    match g.as_ref() {
        None => return Ok(()),
        Some(s) if s.status != Status::Finished || !s.written => {
            return Err("记录还没有写入成功，不能清除（确实要丢弃请用“放弃记录”）".to_string())
        }
        _ => {}
    }
    remove_file(&app)?;
    *g = None;
    drop(g);
    notify(&app);
    Ok(())
}

/// 放弃一个已结束但写不进去的计时（比如内核一直起不来）。这条记录会丢。
#[tauri::command]
pub fn timer_discard(app: AppHandle, state: State<TimerHandle>) -> Result<(), String> {
    let mut g = state.0.lock().unwrap();
    match g.as_ref() {
        None => return Ok(()),
        Some(s) if s.status != Status::Finished => return Err("计时还没有结束".to_string()),
        Some(s) if s.writing => return Err("正在写入，请稍候".to_string()),
        _ => {}
    }
    remove_file(&app)?;
    *g = None;
    drop(g);
    notify(&app);
    Ok(())
}

/// 打开（或唤起）置顶的迷你计时窗口。
#[tauri::command]
pub async fn open_mini(app: AppHandle) -> Result<(), String> {
    show_mini(&app)
}

#[cfg(windows)]
extern "system" {
    fn MessageBeep(kind: u32) -> i32;
}

/// 自然到点的提醒：连响三声系统提示音，并把迷你窗口弹出到最前（没开则新开一个）。
fn remind(app: &AppHandle) {
    std::thread::spawn(|| {
        for _ in 0..3 {
            #[cfg(windows)]
            unsafe {
                MessageBeep(0x30); // MB_ICONEXCLAMATION
            }
            std::thread::sleep(Duration::from_millis(700));
        }
    });
    let _ = show_mini(app);
    if let Some(w) = app.get_webview_window("mini") {
        let _ = w.request_user_attention(Some(tauri::UserAttentionType::Critical));
    }
}

/// 迷你窗口各样式的 (宽, 高, 是否带标题栏)。紧凑样式全是无边框的固定尺寸。
fn mini_geometry(mode: &str) -> (f64, f64, bool) {
    match mode {
        "ring" => (64.0, 64.0, false),
        "bar" => (250.0, 46.0, false),
        "minimal" => (150.0, 22.0, false),
        _ => (250.0, 200.0, true),
    }
}

static LAST_MINI_MODE: Mutex<String> = Mutex::new(String::new());

/// 普通模式的最小尺寸（和 show_mini 建窗时一致）
const MINI_NORMAL_MIN: (f64, f64) = (230.0, 170.0);

/// 迷你窗口的外观：normal 是带标题栏的普通小窗，其余是无边框的紧凑样式（尺寸对应原插件的三种迷你样式）。
#[tauri::command]
pub fn set_mini_mode(app: AppHandle, mode: String) -> Result<(), String> {
    let w = app.get_webview_window("mini").ok_or("迷你窗口未打开")?;
    *LAST_MINI_MODE.lock().unwrap() = mode.clone();
    apply_mini_mode(&w, &mode)?;
    // Windows 上切换标题栏后系统会异步重算窗口框，有时把紧凑窗口撑回较大的尺寸（界面显示异常、变大）。
    // 稍等一下再按目标尺寸确认一次，保证最终尺寸不被系统改写
    let w2 = w.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        // 这 200ms 里又切了样式就不再确认，免得用旧样式覆盖新样式
        if *LAST_MINI_MODE.lock().unwrap() == mode {
            let _ = apply_mini_mode(&w2, &mode);
        }
    });
    Ok(())
}

fn apply_mini_mode(w: &tauri::WebviewWindow, mode: &str) -> Result<(), String> {
    let (width, height, decorations) = mini_geometry(mode);
    let e = |x: tauri::Error| x.to_string();
    // 先放开最小、最大限制：建窗时设的最小尺寸（230×170）比所有紧凑样式都大，不放开就缩不到位
    w.set_min_size(None::<tauri::Size>).map_err(e)?;
    w.set_max_size(None::<tauri::Size>).map_err(e)?;
    // 普通模式可以拖边缘改大（备注输入框随之变大），紧凑样式尺寸固定
    w.set_resizable(decorations).map_err(e)?;
    w.set_decorations(decorations).map_err(e)?;
    // 无边框时不要系统阴影/边框，否则圆环外面会露出一个方框
    w.set_shadow(decorations).map_err(e)?;
    w.set_size(tauri::LogicalSize::new(width, height)).map_err(e)?;
    if decorations {
        w.set_min_size(Some(tauri::LogicalSize::new(MINI_NORMAL_MIN.0, MINI_NORMAL_MIN.1))).map_err(e)?;
    } else {
        // 紧凑样式把最小、最大都钉在目标尺寸上，系统和页面都撑不大
        w.set_min_size(Some(tauri::LogicalSize::new(width, height))).map_err(e)?;
        w.set_max_size(Some(tauri::LogicalSize::new(width, height))).map_err(e)?;
    }
    Ok(())
}

/// 位置还原：找不到迷你窗口时，把它移到“当前能看到的地方”正中间并唤起。
/// 迷你窗口没开就先开一个。坐标用物理像素，多显示器、缩放不同都按目标区域所在位置算。
#[tauri::command]
pub async fn recall_mini(app: AppHandle) -> Result<(), String> {
    recall_mini_now(&app)
}

/// 目标区域：主窗口正显示着就用主窗口；主窗口隐藏或最小化（比如从托盘触发）就用主显示器
fn recall_area(app: &AppHandle) -> Result<(i32, i32, i32, i32), String> {
    if let Some(main) = app.get_webview_window("main") {
        let visible = main.is_visible().unwrap_or(false) && !main.is_minimized().unwrap_or(false);
        if visible {
            let pos = main.outer_position().map_err(|e| e.to_string())?;
            let size = main.outer_size().map_err(|e| e.to_string())?;
            return Ok((pos.x, pos.y, size.width as i32, size.height as i32));
        }
    }
    let monitor = app
        .primary_monitor()
        .map_err(|e| e.to_string())?
        .ok_or("找不到显示器")?;
    let (p, s) = (monitor.position(), monitor.size());
    Ok((p.x, p.y, s.width as i32, s.height as i32))
}

pub fn recall_mini_now(app: &AppHandle) -> Result<(), String> {
    let (ox, oy, ow, oh) = recall_area(app)?;
    show_mini(app)?;
    let mini = app.get_webview_window("mini").ok_or("迷你窗口未打开")?;
    // 刚创建的窗口可能还读不到尺寸，读不到就用当前样式的逻辑尺寸换算
    let (mw, mh) = match mini.outer_size() {
        Ok(s) if s.width > 0 && s.height > 0 => (s.width as i32, s.height as i32),
        _ => {
            let scale = mini.scale_factor().unwrap_or(1.0);
            ((250.0 * scale) as i32, (200.0 * scale) as i32)
        }
    };
    let (x, y) = center_in(ox, oy, ow, oh, mw, mh);
    mini.set_position(tauri::PhysicalPosition::new(x, y)).map_err(|e| e.to_string())?;
    let _ = mini.unminimize();
    let _ = mini.show();
    let _ = mini.set_always_on_top(true);
    let _ = mini.set_focus();
    Ok(())
}

/// 把 (iw×ih) 放到外框 (ox,oy,ow×oh) 正中间；里面比外面大时贴着外框左上角
fn center_in(ox: i32, oy: i32, ow: i32, oh: i32, iw: i32, ih: i32) -> (i32, i32) {
    (ox + ((ow - iw) / 2).max(0), oy + ((oh - ih) / 2).max(0))
}

pub fn show_mini(app: &AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window("mini") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return Ok(());
    }
    tauri::WebviewWindowBuilder::new(app, "mini", tauri::WebviewUrl::App("mini.html".into()))
        .title("番茄钟")
        .skip_taskbar(true)
        .inner_size(250.0, 200.0)
        .min_inner_size(230.0, 170.0)
        .resizable(true)
        .always_on_top(true)
        .build()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(status: Status, kind: &str, written: bool, work_ms: Option<i64>) -> TimerState {
        TimerState {
            task: TaskRef {
                id: "reminder_1".to_string(),
                title: "测试任务".to_string(),
                block_id: None,
            },
            planned_ms: 5 * 60_000,
            started_at: 0,
            paused_total: 0,
            paused_at: None,
            status,
            actual_ms: 0,
            completed: true,
            ended_at: 0,
            written,
            session_id: None,
            duration: None,
            kind: kind.to_string(),
            awaiting_note: false,
            note: String::new(),
            port: 6806,
            work_ms,
            cycle_count: 0,
            writing: false,
            error: None,
            recovered: false,
        }
    }

    #[test]
    fn next_work_reuses_previous_work_duration() {
        let s = st(Status::Finished, "shortBreak", true, Some(40 * 60_000));
        assert_eq!(plan_next_work(&s, None).unwrap(), 40 * 60_000);
    }

    #[test]
    fn next_work_explicit_minutes_wins() {
        let s = st(Status::Finished, "longBreak", true, Some(40 * 60_000));
        assert_eq!(plan_next_work(&s, Some(10.0)).unwrap(), 10 * 60_000);
    }

    #[test]
    fn next_work_ignores_invalid_minutes() {
        let s = st(Status::Finished, "shortBreak", true, Some(30 * 60_000));
        assert_eq!(plan_next_work(&s, Some(0.0)).unwrap(), 30 * 60_000);
        assert_eq!(plan_next_work(&s, Some(-5.0)).unwrap(), 30 * 60_000);
    }

    #[test]
    fn next_work_defaults_to_25_without_history() {
        // 老版本 timer.json 没有 work_ms
        let s = st(Status::Finished, "shortBreak", true, None);
        assert_eq!(plan_next_work(&s, None).unwrap(), 25 * 60_000);
    }

    #[test]
    fn next_work_rejected_unless_finished_written_break() {
        let running = st(Status::Running, "shortBreak", false, None);
        assert!(plan_next_work(&running, None).is_err());
        let not_written = st(Status::Finished, "shortBreak", false, None);
        assert!(plan_next_work(&not_written, None).is_err());
        let work = st(Status::Finished, "work", true, Some(25 * 60_000));
        assert!(plan_next_work(&work, None).is_err());
    }

    fn cfg() -> CycleCfg {
        CycleCfg { enabled: true, short_min: 5.0, long_min: 15.0, long_every: 4 }
    }

    /// 一个“自然到点、已写入”的已结束状态
    fn done(kind: &str, count: u32) -> TimerState {
        let mut s = st(Status::Finished, kind, true, Some(25 * 60_000));
        s.cycle_count = count;
        s.completed = true;
        s
    }

    #[test]
    fn loop_work_goes_to_short_break_and_counts() {
        let n = loop_next(&done("work", 0), &cfg(), 1000).unwrap();
        assert_eq!(n.kind, "shortBreak");
        assert_eq!(n.planned_ms, 5 * 60_000);
        assert_eq!(n.cycle_count, 1);
        assert_eq!(n.status, Status::Running);
        assert_eq!(n.work_ms, Some(25 * 60_000));
    }

    #[test]
    fn loop_every_fourth_work_goes_to_long_break() {
        let n = loop_next(&done("work", 3), &cfg(), 0).unwrap();
        assert_eq!(n.kind, "longBreak");
        assert_eq!(n.planned_ms, 15 * 60_000);
        assert_eq!(n.cycle_count, 4);
        let n = loop_next(&done("work", 4), &cfg(), 0).unwrap();
        assert_eq!(n.kind, "shortBreak");
    }

    #[test]
    fn loop_break_goes_back_to_work_with_same_duration() {
        let n = loop_next(&done("shortBreak", 1), &cfg(), 0).unwrap();
        assert_eq!(n.kind, "work");
        assert_eq!(n.planned_ms, 25 * 60_000);
        assert_eq!(n.cycle_count, 1);
        assert_eq!(n.task.id, "reminder_1");
    }

    #[test]
    fn loop_does_not_advance_when_off_or_unfinished_work() {
        let off = CycleCfg { enabled: false, ..cfg() };
        assert!(loop_next(&done("work", 0), &off, 0).is_none());
        // 提前结束（completed=false）：用户主动停了，循环断开
        let mut early = done("work", 0);
        early.completed = false;
        assert!(loop_next(&early, &cfg(), 0).is_none());
        // 记录没写入 / 写入中 / 写入失败 / 等备注 / 程序重启恢复出来的：都不自动接
        let mut s = done("work", 0);
        s.written = false;
        assert!(loop_next(&s, &cfg(), 0).is_none());
        let mut s = done("work", 0);
        s.writing = true;
        assert!(loop_next(&s, &cfg(), 0).is_none());
        let mut s = done("work", 0);
        s.error = Some("x".to_string());
        assert!(loop_next(&s, &cfg(), 0).is_none());
        let mut s = done("work", 0);
        s.awaiting_note = true;
        assert!(loop_next(&s, &cfg(), 0).is_none());
        let mut s = done("shortBreak", 1);
        s.recovered = true;
        assert!(loop_next(&s, &cfg(), 0).is_none());
        let mut s = done("work", 0);
        s.status = Status::Running;
        assert!(loop_next(&s, &cfg(), 0).is_none());
    }

    #[test]
    fn loop_falls_back_on_bad_minutes_and_interval() {
        let bad = CycleCfg { enabled: true, short_min: 0.0, long_min: -1.0, long_every: 0 };
        // long_every=0 按 1 处理：每个番茄后都是长休息，时长非法退回 15 分钟
        let n = loop_next(&done("work", 0), &bad, 0).unwrap();
        assert_eq!(n.kind, "longBreak");
        assert_eq!(n.planned_ms, 15 * 60_000);
        assert!(bad.validate().is_err());
        assert!(cfg().validate().is_ok());
    }

    #[test]
    fn old_config_without_cycle_still_parses() {
        let json = r#"{"kernel_path":"","workspace":"","port":6806}"#;
        let c: crate::Config = serde_json::from_str(json).unwrap();
        assert_eq!(c.cycle, CycleCfg::default());
        assert!(!c.cycle.enabled);
    }

    #[test]
    fn old_timer_state_without_cycle_count_still_parses() {
        let json = r#"{"task":{"id":"a","title":"t"},"planned_ms":1,"started_at":0,"paused_total":0,"paused_at":null,
            "status":"finished","actual_ms":1,"completed":true,"ended_at":1,"written":true,"session_id":null,"duration":null,"port":6806}"#;
        let s: TimerState = serde_json::from_str(json).unwrap();
        assert_eq!(s.cycle_count, 0);
    }

    #[test]
    fn mini_compact_sizes_fit_below_normal_minimum() {
        for m in ["ring", "bar", "minimal"] {
            let (w, h, decor) = mini_geometry(m);
            assert!(!decor);
            // 这些尺寸都小于普通模式的最小尺寸，所以切换时必须先放开最小限制
            assert!(w < MINI_NORMAL_MIN.0 || h < MINI_NORMAL_MIN.1);
        }
        assert_eq!(mini_geometry("normal"), (250.0, 200.0, true));
    }

    #[test]
    fn center_in_centers_and_clamps() {
        assert_eq!(center_in(100, 50, 800, 600, 250, 200), (375, 250));
        // 里面比外面大：贴左上角，不往外偏
        assert_eq!(center_in(100, 50, 200, 100, 250, 200), (100, 50));
        // 多显示器负坐标
        assert_eq!(center_in(-1920, 0, 800, 600, 250, 200), (-1645, 200));
    }
}
