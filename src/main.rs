#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod clients;
mod collector;
mod formats;
mod opencode;
#[cfg(windows)]
mod window;

use std::{env, path::PathBuf};

fn main() {
    let mut args = env::args_os().skip(1);
    let action = args.next();
    if action.as_deref() == Some(std::ffi::OsStr::new("--license")) {
        let output = args.next().map(PathBuf::from).expect("需要输出文件路径");
        std::fs::write(output, include_str!("../THIRD-PARTY-LICENSE.txt")).expect("写入许可失败");
        return;
    }
    if action.as_deref() == Some(std::ffi::OsStr::new("--scan-once")) {
        let output = args.next().map(PathBuf::from).expect("需要输出文件路径");
        let data = args.next().map(PathBuf::from).unwrap_or_else(data_dir);
        let mut monitor = collector::Collector::open(&data, collector::Sources::local())
            .expect("无法打开统计数据库");
        let result = monitor.refresh(|| true).expect("统计失败");
        std::fs::write(output, serde_json::to_vec_pretty(&result).unwrap()).expect("写入结果失败");
        return;
    }
    #[cfg(windows)]
    window::run();
}

fn data_dir() -> PathBuf {
    PathBuf::from(env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA")).join("TokenMonitor")
}
