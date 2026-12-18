use std::fs;
use std::time::{Duration, Instant};

use onez_core::daemon::{
    connect_or_spawn, ping_endpoint, read_daemon_file, restart_daemon, stop_daemon,
};
use onez_core::AppPaths;

#[test]
fn restart_daemon_replaces_the_external_process() {
    let root = std::env::temp_dir().join(format!(
        "1z-daemon-restart-{}",
        onez_core::util::new_id("t")
    ));
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    std::env::set_var("1Z_HOME", &home);
    std::env::set_var("1Z_DAEMON_BIN", env!("CARGO_BIN_EXE_1z-daemon"));
    let paths = AppPaths::at(&home);

    let first_client = connect_or_spawn(&paths).expect("start daemon");
    let first = read_daemon_file(&paths).expect("daemon discovery file");
    assert!(ping_endpoint(&first.endpoint()));

    let second_client = restart_daemon(&paths).expect("restart daemon");
    let second = read_daemon_file(&paths).expect("new daemon discovery file");
    assert_ne!(
        first.pid, second.pid,
        "restart must replace the daemon process"
    );
    assert_ne!(first.port, second.port, "restarted daemon binds a new port");
    assert!(ping_endpoint(&second.endpoint()));
    assert!(!ping_endpoint(&first.endpoint()), "old daemon must stop");
    assert!(second_client.list_sessions().unwrap().is_empty());

    drop(first_client);
    drop(second_client);
    stop_daemon(&paths).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while ping_endpoint(&second.endpoint()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!ping_endpoint(&second.endpoint()));
    let _ = fs::remove_dir_all(root);
}
