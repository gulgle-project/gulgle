fn main() {
    // Rebuild when migrations change; sqlx::migrate! embeds them.
    println!("cargo:rerun-if-changed=migrations");
}
