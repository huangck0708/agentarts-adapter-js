//! 入站与执行常驻沙箱的入口，负责装配 API Handler 和 Worker。

fn main() {
    println!(
        "{} {} (API Handler + Worker)",
        env!("CARGO_BIN_NAME"),
        env!("CARGO_PKG_VERSION")
    );
    println!("当前仅验证程序入口，尚未启动 HTTP 监听或 Inbox 消费。");
}
