fn main() {
    println!("cargo::rerun-if-changed=../../assets/locales");
    println!("cargo::rerun-if-changed=../../assets/locales/en.json");
    println!("cargo::rerun-if-changed=../../assets/locales/zh-CN.json");
}
