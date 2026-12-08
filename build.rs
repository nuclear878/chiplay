use std::env;
use std::fs;
use std::io;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let bin_dir = Path::new("bin");

    if !bin_dir.exists() {
        fs::create_dir_all(bin_dir).expect("Не удалось создать папку bin");
    }

    let base_url = concat!(
        "https://github.com",
        "/yt-dlp/yt-dlp/",
        "/releases/latest/download"
    );

    let (file_url, filename) = match target_os.as_str() {
        "windows" => (format!("{}/yt-dlp.exe", base_url), "yt-dlp.exe"),
        "macos" => (format!("{}/yt-dlp_macos", base_url), "yt-dlp"),
        _ => (format!("{}/yt-dlp_linux", base_url), "yt-dlp"),
    };

    let dest_path = bin_dir.join(filename);
    println!("cargo:rerun-if-changed={}", dest_path.display());

    // Проверяем, что файл существует и весит больше 1 МБ
    let is_valid = fs::metadata(&dest_path)
        .map(|m| m.len() > 1_000_000)
        .unwrap_or(false);

    if !is_valid {
        println!("cargo:warning=Скачивание {} с GitHub...", filename);

        let mut response = ureq::get(&file_url)
            .call()
            .expect("Ошибка сети при скачивании yt-dlp");

        let mut reader = response.body_mut().as_reader();
        let mut file = fs::File::create(&dest_path)
            .expect("Не удалось создать файл в папке bin");

        io::copy(&mut reader, &mut file)
            .expect("Ошибка сохранения бинарника yt-dlp");
    }
}

