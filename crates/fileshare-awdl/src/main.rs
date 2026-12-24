#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod netlink;
#[cfg(any(target_os = "linux", test))]
mod node;
#[cfg(any(target_os = "linux", test))]
mod order;
#[cfg(any(target_os = "linux", test))]
mod pace;
#[cfg(any(target_os = "linux", test))]
mod wire;

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("AWDL runs on Linux only.");
    std::process::exit(1);
}
