fn main() {
    // 使用 Cargo 官方长期支持的 DEBUG 环境变量来判断当前的编译 Profile。
    // 如果包含调试信息则 DEBUG 为 "true"，此时标记为 "debug"，否则标记为 "release"。
    // 这种写法避免了使用已废弃的 PROFILE 变量，同时消除了 unknown 兜底分支。
    let is_debug = std::env::var("DEBUG").map(|v| v == "true").unwrap_or(false);
    let profile = if is_debug { "debug" } else { "release" };
    println!("cargo:rustc-env=BUILD_PROFILE={}", profile);
}
