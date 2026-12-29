fn main() {
    println!("cargo:rerun-if-changed=src/ultra.cpp");
    cc::Build::new().cpp(true).file("src/ultra.cpp").flag_if_supported("/std:c++17").compile("ultra");
}
