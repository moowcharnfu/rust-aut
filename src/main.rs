use rust_aut::{ax, input, permissions, recorder, replayer, script, session, util};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command as ProcessCommand;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "rust-aut-cli",
    version,
    about = "跨平台 UI 自动化录制与回放工具"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 检查辅助功能与输入监听权限
    Doctor,
    /// 输出鼠标位置或指定坐标下的 AX 元素信息
    Inspect {
        #[arg(long)]
        x: Option<f64>,
        #[arg(long)]
        y: Option<f64>,
    },
    /// 录制鼠标点击与键盘操作
    Record {
        #[arg(short, long, default_value = "script.json")]
        output: PathBuf,
        #[arg(long)]
        name: Option<String>,
        /// 录制指定秒数后自动停止
        #[arg(long)]
        max_seconds: Option<u64>,
    },
    /// 按 JSON 脚本回放操作
    Replay {
        script: PathBuf,
        /// 回放速度倍率，2.0 表示延迟减半
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        /// 仅定位并打印，不模拟输入
        #[arg(long)]
        dry_run: bool,
        /// 任一断言或步骤失败后立即停止
        #[arg(long)]
        strict: bool,
        /// AX 定位失败时显式允许回退到录制坐标
        #[arg(long)]
        allow_coordinate_fallback: bool,
    },
    /// 在运行时浏览器会话中执行命令，结束后清理 Cookie/存储
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
}

#[derive(Subcommand)]
enum SessionCommand {
    /// 准备浏览器会话，执行子命令，然后清理
    Run {
        #[arg(long, value_enum)]
        engine: session::SessionEngine,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        url: Option<String>,
        /// 保留 RUST_AUT_SECRET_* 环境变量传给子命令（如回放含 typeSecret
        /// 的脚本时需要运行时密码）。默认剥离以防密钥泄漏到非受控子进程。
        #[arg(long)]
        allow_secrets: bool,
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<String>,
    },
}

fn terminate_child(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } == 0 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        let mut killer = std::process::Command::new("taskkill");
        session::sanitize_browser_command(&mut killer);
        if let Ok(mut killer) = killer
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if killer.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if killer.try_wait().ok().flatten().is_none() {
                let _ = killer.kill();
                let _ = killer.wait();
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("错误: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    util::init_logger();
    util::install_interrupt_handler()?;
    let cli = Cli::parse();
    match cli.command {
        Command::Doctor => permissions::doctor(),
        Command::Inspect { x, y } => inspect(x, y),
        Command::Record {
            output,
            name,
            max_seconds,
        } => record(output, name, max_seconds),
        Command::Replay {
            script,
            speed,
            dry_run,
            strict,
            allow_coordinate_fallback,
        } => replay(script, speed, dry_run, strict, allow_coordinate_fallback),
        Command::Session { command } => session_command(command),
    }
}

fn inspect(x: Option<f64>, y: Option<f64>) -> Result<()> {
    permissions::ensure_ax_trusted()?;
    let [x, y] = match (x, y) {
        (Some(x), Some(y)) => [x, y],
        (None, None) => {
            let (x, y) = input::cursor_position()?;
            [f64::from(x), f64::from(y)]
        }
        _ => bail!("--x 与 --y 必须同时提供"),
    };
    let Some(element) = ax::hit_test(x, y)? else {
        bail!("坐标 ({x:.1}, {y:.1}) 下没有 AX 元素");
    };
    let info = ax::element_info(&element)?;
    println!("坐标: ({x:.1}, {y:.1})");
    println!("role: {}", info.role);
    println!("subrole: {:?}", info.subrole);
    println!("title: {:?}", info.title);
    println!("identifier: {:?}", info.identifier);
    println!("description: {:?}", info.description);
    println!("placeholder: {:?}", info.placeholder);
    println!("domIdentifier: {:?}", info.dom_identifier);
    println!("help: {:?}", info.help);
    println!("position: {:?}", info.point);
    println!("size: {:?}", info.size);
    println!("windowTitle: {:?}", info.window_title);
    println!("actions: {:?}", ax::action_names(&element)?);
    println!("attributes: {:?}", ax::attribute_names(&element)?);
    println!("path:");
    for (index, part) in info.path.iter().enumerate() {
        println!("  {index}: {} {:?}", part.role, part.title);
    }
    Ok(())
}

fn record(output: PathBuf, name: Option<String>, max_seconds: Option<u64>) -> Result<()> {
    permissions::ensure_ax_trusted()?;
    permissions::ensure_recording_permissions()?;
    // 多实例并发录制会互相干扰全局事件钩子（CGEventTap/SetWindowsHookEx/
    // XInput2 均为进程级全局钩子），通过内核级文件锁拒绝并发录制。
    // 使用 File::try_lock（Rust 1.89 稳定）：持锁进程崩溃或被强杀时锁由内核
    // 自动释放，不会像 create_new 锁文件那样残留导致后续录制永久被拒。
    // 锁文件按当前用户区分：同用户多个进程仍共享同一锁（全局事件钩子互扰需
    // 跨进程互斥），不同用户互不影响，避免多用户共享 /tmp 时被其他用户预先
    // 创建同名锁文件而拒绝本用户录制。内核文件锁语义不变。
    let lock_name = {
        #[cfg(unix)]
        {
            format!("rust-aut-record-{}.lock", unsafe { libc::geteuid() })
        }
        #[cfg(not(unix))]
        {
            format!(
                "rust-aut-record-{}.lock",
                std::env::var("USERNAME").unwrap_or_else(|_| format!("{}", std::process::id()))
            )
        }
    };
    let lock_path = std::env::temp_dir().join(lock_name);
    let _lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("打开录制锁文件失败：{}", lock_path.display()))?;
    match _lock_file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!(
                "已有另一个录制进程在运行（锁文件 {}），请等待其结束后再开始",
                lock_path.display()
            );
        }
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(error).with_context(|| format!("获取录制锁失败：{}", lock_path.display()));
        }
    }
    println!("开始录制：点击目标应用并执行操作，按 Ctrl+C 或 ESC 停止（达到时限也会停止）。");
    let result = (|| -> Result<()> {
        let script = recorder::record(name, max_seconds)?;
        script.save(&output)?;
        println!(
            "已保存 {} 个步骤到 {}",
            script.steps.len(),
            output.display()
        );
        println!("提示：脚本可能包含敏感输入，请勿提交到版本库。");
        if script.steps.is_empty() {
            println!("警告：没有录制到任何操作。");
        }
        Ok(())
    })();
    // 锁随 File 句柄在函数返回时由内核自动释放；不删除锁文件，避免与下一持锁者
    // 重建 inode 造成双持锁竞态。
    result
}

fn replay(
    path: PathBuf,
    speed: f64,
    dry_run: bool,
    strict: bool,
    allow_coordinate_fallback: bool,
) -> Result<()> {
    permissions::ensure_ax_trusted()?;
    let script = script::Script::load(&path)?;
    println!(
        "回放 {}（{} 个步骤，speed={speed}，dryRun={dry_run}，strict={strict}，coordinateFallback={allow_coordinate_fallback}）",
        path.display(),
        script.steps.len()
    );
    let options = replayer::ReplayOptions {
        speed,
        dry_run,
        strict,
        allow_coordinate_fallback,
    };
    #[cfg(target_os = "macos")]
    let report =
        rust_aut::input_macos::run_with_main_queue(move || replayer::replay(&script, &options))?;
    #[cfg(not(target_os = "macos"))]
    let report = replayer::replay(&script, &options)?;
    println!(
        "完成: 执行 {} 步，通过 {}，失败 {}，耗时 {} ms",
        report.attempted, report.passed, report.failed, report.elapsed_ms
    );
    if !report.success() {
        bail!("回放失败，共 {} 个步骤未通过", report.failed);
    }
    Ok(())
}

fn session_command(command: SessionCommand) -> Result<()> {
    let SessionCommand::Run {
        engine,
        app,
        url,
        allow_secrets,
        command,
    } = command;
    if command.is_empty() {
        bail!("session run 缺少子命令");
    }
    let config = session::SessionConfig::from_env()?;
    let mut browser = session::BrowserSession::new(engine, app, url, config)?;
    println!("准备浏览器会话: {}", browser.summary());
    browser.prepare()?;

    let mut child = ProcessCommand::new(&command[0]);
    child.args(&command[1..]);
    #[cfg(unix)]
    child.process_group(0);
    // 默认剥离 RUST_IE_* 与 RUST_AUT_SECRET_*：否则用户在 shell 中导出的
    // typeSecret 运行时密码与浏览器会话配置会明文泄漏到非受控子进程及其后代。
    // 用户显式 --allow-secrets 时保留 RUST_AUT_SECRET_*（子命令需要运行时
    // 密码），但 RUST_IE_* 始终剥离，避免浏览器会话配置泄漏到任意子命令。
    if allow_secrets {
        session::sanitize_browser_command_preserving_secrets(&mut child);
    } else {
        session::sanitize_browser_command(&mut child);
    }
    let result = (|| -> Result<std::process::ExitStatus> {
        let mut child = child.spawn().context("启动子命令失败")?;
        loop {
            if util::interrupted() {
                terminate_child(&mut child);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    if child.try_wait().context("等待子命令失败")?.is_some() {
                        bail!("用户中断");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let _ = child.kill();
                let _ = child.wait();
                bail!("用户中断，子进程回收超时");
            }
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => {}
                Err(error) => {
                    terminate_child(&mut child);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while std::time::Instant::now() < deadline {
                        if child.try_wait().ok().flatten().is_some() {
                            return Err(error).context("等待子命令失败");
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error).context("等待子命令失败");
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    })();
    let cleanup = browser.cleanup();
    match result {
        Ok(status) if status.success() => {
            cleanup?;
            Ok(())
        }
        Ok(status) => {
            let cleanup_message = cleanup
                .as_ref()
                .err()
                .map(|error| format!("；清理失败: {error:#}"))
                .unwrap_or_default();
            bail!("子命令退出码 {status}{cleanup_message}")
        }
        Err(error) => {
            let error = error.context("启动子命令失败");
            match cleanup {
                Ok(()) => Err(error),
                Err(cleanup_error) => {
                    Err(error).context(format!("浏览器会话清理失败: {cleanup_error:#}"))
                }
            }
        }
    }
}
