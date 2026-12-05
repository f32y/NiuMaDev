fn main() {
    println!("cargo::rerun-if-changed=locales");
    println!("cargo::rerun-if-changed=locales/en.json");
    println!("cargo::rerun-if-changed=locales/zh-CN.json");
}
