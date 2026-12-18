use onez_core::daemon;
use onez_core::AppPaths;

fn main() {
    let paths = AppPaths::discover();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None | Some("serve") => daemon::run_external(paths),
        Some("stop") => daemon::stop_daemon(&paths),
        Some("--help") | Some("-h") => {
            println!(
                "1z-daemon — 1z background agent daemon\n\nUSAGE:\n  1z-daemon            Start the daemon (connects to existing one if already running)\n  1z-daemon stop       Ask the running daemon to shut down"
            );
            Ok(())
        }
        Some(other) => Err(format!("未知参数：{other}（使用 --help 查看用法）")),
    };
    if let Err(err) = result {
        eprintln!("1z-daemon: {err}");
        std::process::exit(1);
    }
}
