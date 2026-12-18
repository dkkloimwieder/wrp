fn main() {
    // Rebuild the embedded migrator when new migration files appear.
    println!("cargo::rerun-if-changed=../../migrations");
}
