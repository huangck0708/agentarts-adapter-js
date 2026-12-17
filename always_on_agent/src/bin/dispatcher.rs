//! 出站投递常驻沙箱的入口，负责装配 Dispatcher。

fn main() {
    println!(
        "{} {} (Dispatcher)",
        env!("CARGO_BIN_NAME"),
        env!("CARGO_PKG_VERSION")
    );
    println!("当前仅验证程序入口，尚未启动 Outbox 消费或渠道投递。");
}
