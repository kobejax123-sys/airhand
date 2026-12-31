//! 管理界面。运行中的服务把状态放在内存里，改配置和配对记录后要重启它才生效。

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_link::ServerState;
use airhand_link::host::{Paired, Pairing};
use airhand_link::net::parse_fingerprint;
use anyhow::{Context, Result, bail};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListState, Paragraph, Wrap};

use crate::store::{self, Config, SavedPairing, Store};

const UNIT: &str = "airhand-host";
const REFRESH: Duration = Duration::from_secs(1);

/// 每行分成图标和文字两段，颜色取自应用图标
const LOGO: [(&str, &str); 4] = [
    (" ▄▀▀▀    ", ""),
    ("█ ▄▀▀    ", "▄▀█ █ █▀█ █ █ ▄▀█ █▄ █ █▀▄"),
    ("█ █ █▄   ", "█▀█ █ █▀▄ █▀█ █▀█ █ ▀█ █▄▀"),
    ("    ▀█▄  ", ""),
];
const CYAN: Color = Color::Rgb(0x00, 0xc8, 0xff);
const BLUE: Color = Color::Rgb(0x00, 0x99, 0xff);
/// 终端矮于这个行数就不画 logo，留给设备列表
const LOGO_MIN_HEIGHT: u16 = 21;

#[derive(Default, Clone, Copy)]
struct Service {
    installed: bool,
    running: bool,
}

struct View {
    service: Service,
    config: Option<Config>,
    store: Arc<Store>,
}

impl View {
    fn load(dir: &Path) -> Result<Self> {
        Ok(Self {
            service: service(),
            config: Config::load(dir)?,
            store: Store::open(dir)?,
        })
    }

    fn paired(&self) -> Vec<Paired> {
        self.store.pairing().map(|p| p.paired).unwrap_or_default()
    }
}

enum Action {
    Start,
    Stop,
    NewCode,
    Remove(Paired),
    SetServer(Config),
}

enum Mode {
    Browse,
    Confirm(Action),
    Server(String),
    Fingerprint { server: String, input: String },
}

fn systemctl(args: &[&str]) -> Result<String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("can't run systemctl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn service() -> Service {
    let Ok(text) = systemctl(&["show", "-p", "LoadState", "-p", "ActiveState", UNIT]) else {
        return Service::default();
    };
    let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
    Service {
        installed: value("LoadState=") == Some("loaded"),
        running: !matches!(value("ActiveState="), Some("inactive" | "failed") | None),
    }
}

/// 改配置或配对记录：服务在跑就改完重启它；没在跑就要确认没有手动启动的 `run`
fn modify(dir: &Path, change: impl FnOnce() -> Result<()>) -> Result<&'static str> {
    let running = service().running;
    let _lock = (!running).then(|| store::lock(dir)).transpose()?;
    change()?;
    if running {
        systemctl(&["restart", UNIT])?;
        return Ok("已保存，服务已重启");
    }
    Ok("已保存")
}

fn apply(dir: &Path, action: Action) -> Result<&'static str> {
    match action {
        Action::Start => systemctl(&["start", UNIT]).map(|_| "服务已启动"),
        Action::Stop => systemctl(&["stop", UNIT]).map(|_| "服务已停止（下次开机仍会自启）"),
        Action::NewCode => modify(dir, || {
            let store = Store::open(dir)?;
            Pairing::new(store.pairing(), SavedPairing(store.clone())).new_code();
            Ok(())
        }),
        Action::Remove(device) => modify(dir, || Store::open(dir)?.remove_paired(&device.key)),
        Action::SetServer(config) => modify(dir, || config.save(dir)),
    }
}

/// 确认框里的话。`inside`：这个界面自己就开在 Airhand 远程终端里
fn warning(action: &Action, running: bool, inside: bool) -> String {
    let mut text = match action {
        Action::Start => "启动服务？".to_string(),
        Action::Stop => "停止服务？所有远程终端都会结束。".to_string(),
        Action::NewCode => "换一个配对码？".to_string(),
        Action::Remove(p) => format!("移除已配对设备“{}”？", p.name),
        Action::SetServer(c) => format!("把中转服务器改为 {}？", c.server),
    };
    if running && !matches!(action, Action::Start | Action::Stop) {
        text.push_str("服务会重启，所有远程终端都会结束。");
    }
    if running && inside && !matches!(action, Action::Start) {
        text.push_str("你正在 Airhand 远程终端里，这个界面也会随之关闭。");
        match action {
            Action::Stop => text.push_str("停止后无法再远程连回来！"),
            Action::SetServer(_) => text.push_str("地址或指纹填错就连不回来了！"),
            _ => {}
        }
    }
    text
}

fn date(ms: i64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return String::new();
    }
    format!(
        "{}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

fn draw(
    f: &mut Frame,
    view: &View,
    list: &mut ListState,
    mode: &Mode,
    message: &str,
    inside: bool,
) {
    let logo_height = if f.area().height >= LOGO_MIN_HEIGHT {
        LOGO.len() as u16
    } else {
        0
    };
    let [logo, top, middle, bottom] = Layout::vertical([
        Constraint::Length(logo_height),
        Constraint::Length(8),
        Constraint::Min(3),
        Constraint::Length(6),
    ])
    .areas(f.area());
    let lines = LOGO.map(|(icon, name)| {
        Line::from(vec![
            Span::styled(icon, Style::new().fg(CYAN)),
            Span::styled(name, Style::new().fg(BLUE)),
        ])
    });
    f.render_widget(Paragraph::new(lines.to_vec()), logo);

    let service = match (view.service.installed, view.service.running) {
        (false, _) => "未安装（安装方法见使用文档）",
        (true, true) => "运行中",
        (true, false) => "已停止",
    };
    let link = match view.store.link_state() {
        _ if !view.service.running => "-".to_string(),
        Some(ServerState::Connected) => "已连接".to_string(),
        Some(ServerState::Connecting) => "连接中".to_string(),
        Some(ServerState::Disconnected { reason }) => format!("已断开：{reason:?}"),
        None => "未知（重启服务后显示）".to_string(),
    };
    let (server, fingerprint) = view.config.as_ref().map_or(("未配置", ""), |c| {
        (c.server.as_str(), c.fingerprint.as_str())
    });
    let code = view
        .store
        .reclaim()
        .map_or("-".to_string(), |r| format!("{:06}", r.code));
    let pairing = view.store.pairing().map_or("-".to_string(), |p| {
        let locked = if p.locked {
            "（已锁定，按 n 换码解除）"
        } else {
            ""
        };
        format!("{}{locked}", p.code)
    });
    let status = vec![
        Line::from(format!("服务      {service}")),
        Line::from(format!("连接      {link}")),
        Line::from(format!("服务器    {server}")),
        Line::from(format!("指纹      {fingerprint}")),
        Line::from(format!("控制码    {code}")),
        Line::from(format!("配对码    {pairing}")),
    ];
    f.render_widget(
        Paragraph::new(status).block(Block::bordered().title(" Airhand Host ")),
        top,
    );

    let devices = view.paired().into_iter().map(|p| {
        let key = p.key.get(..8).unwrap_or(&p.key);
        format!("{}  {key}  {}", date(p.since), p.name)
    });
    f.render_stateful_widget(
        List::new(devices)
            .block(Block::bordered().title(" 已配对设备 "))
            .highlight_symbol("> ")
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        middle,
        list,
    );

    let (prompt, keys) = match mode {
        Mode::Browse => (
            message.to_string(),
            "↑↓ 选择  d 移除  n 换配对码  s 改服务器  a 启动/停止  q 退出",
        ),
        Mode::Confirm(action) => (
            warning(action, view.service.running, inside),
            "y 确认  其他键取消",
        ),
        Mode::Server(input) => (
            format!("服务器 host:port: {input}_"),
            "Enter 下一步  Ctrl+U 清空  Esc 取消",
        ),
        Mode::Fingerprint { input, .. } => (
            format!("指纹: {input}_"),
            "Enter 保存  Ctrl+U 清空  Esc 取消",
        ),
    };
    let [text, hint] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(bottom);
    f.render_widget(
        Paragraph::new(prompt)
            .wrap(Wrap { trim: false })
            .block(Block::bordered()),
        text,
    );
    f.render_widget(Paragraph::new(keys), hint);
}

fn edit(input: &mut String, key: KeyEvent) {
    match key.code {
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
        KeyCode::Char(c) => input.push(c),
        KeyCode::Backspace => {
            input.pop();
        }
        _ => {}
    }
}

/// 处理一个按键，返回下一个状态和要执行的操作
fn handle(
    mode: Mode,
    key: KeyEvent,
    view: &View,
    list: &mut ListState,
    message: &mut String,
) -> (Mode, Option<Action>) {
    match mode {
        Mode::Browse => {
            message.clear();
            let mode = match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    list.select_previous();
                    Mode::Browse
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    list.select_next();
                    Mode::Browse
                }
                KeyCode::Char('d') => {
                    match list.selected().and_then(|i| view.paired().get(i).cloned()) {
                        Some(p) => Mode::Confirm(Action::Remove(p)),
                        None => Mode::Browse,
                    }
                }
                KeyCode::Char('n') => Mode::Confirm(Action::NewCode),
                KeyCode::Char('s') => Mode::Server(
                    view.config
                        .as_ref()
                        .map_or(String::new(), |c| c.server.clone()),
                ),
                KeyCode::Char('a') if !view.service.installed => {
                    *message = "服务未安装".into();
                    Mode::Browse
                }
                KeyCode::Char('a') if view.service.running => Mode::Confirm(Action::Stop),
                KeyCode::Char('a') => Mode::Confirm(Action::Start),
                _ => Mode::Browse,
            };
            (mode, None)
        }
        Mode::Confirm(action) => {
            let yes = key.code == KeyCode::Char('y');
            (Mode::Browse, yes.then_some(action))
        }
        Mode::Server(mut input) => match key.code {
            KeyCode::Esc => (Mode::Browse, None),
            KeyCode::Enter => {
                let server = input.trim().to_string();
                if !server.contains(':') {
                    *message = "地址要写成 host:port".into();
                    return (Mode::Browse, None);
                }
                let input = view
                    .config
                    .as_ref()
                    .map_or(String::new(), |c| c.fingerprint.clone());
                (Mode::Fingerprint { server, input }, None)
            }
            _ => {
                edit(&mut input, key);
                (Mode::Server(input), None)
            }
        },
        Mode::Fingerprint { server, mut input } => match key.code {
            KeyCode::Esc => (Mode::Browse, None),
            KeyCode::Enter => {
                let fingerprint = input.trim().to_string();
                if !matches!(parse_fingerprint(&fingerprint), Ok(Some(_))) {
                    *message = "指纹要是 64 位十六进制".into();
                    return (Mode::Browse, None);
                }
                let config = Config {
                    server,
                    fingerprint,
                };
                (Mode::Confirm(Action::SetServer(config)), None)
            }
            _ => {
                edit(&mut input, key);
                (Mode::Fingerprint { server, input }, None)
            }
        },
    }
}

pub fn run(dir: &Path) -> Result<()> {
    // 远程终端给 shell 设的环境变量
    let inside = std::env::var("TERM_PROGRAM").is_ok_and(|v| v == "Airhand");
    let mut view = View::load(dir)?;
    let mut loaded = Instant::now();
    let mut list = ListState::default().with_selected(Some(0));
    let mut mode = Mode::Browse;
    let mut message = String::new();
    let mut terminal = ratatui::init();
    let result = loop {
        if let Err(e) = terminal.draw(|f| draw(f, &view, &mut list, &mode, &message, inside)) {
            break Err(e.into());
        }
        let key = match event::poll(REFRESH.saturating_sub(loaded.elapsed())) {
            Ok(true) => match event::read() {
                Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => Some(k),
                Ok(_) => None,
                Err(e) => break Err(e.into()),
            },
            Ok(false) => None,
            Err(e) => break Err(e.into()),
        };
        let mut reload = loaded.elapsed() >= REFRESH;
        if let Some(key) = key {
            let ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            let quit = matches!(mode, Mode::Browse)
                && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc);
            if ctrl_c || quit {
                break Ok(());
            }
            let (next, action) = handle(mode, key, &view, &mut list, &mut message);
            mode = next;
            if let Some(action) = action {
                message = match apply(dir, action) {
                    Ok(done) => done.into(),
                    Err(e) => format!("失败：{e:#}"),
                };
                reload = true;
            }
        }
        if reload {
            match View::load(dir) {
                Ok(v) => view = v,
                Err(e) => message = format!("读取失败：{e:#}"),
            }
            loaded = Instant::now();
        }
    };
    ratatui::restore();
    result
}
