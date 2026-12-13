use argon2::Argon2;
use argon2::password_hash::PasswordHasher;

fn main() {
    let password = std::env::args().nth(1).expect("usage: genhash <password>");
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .expect("hash failed");
    println!("{}", hash);
}
