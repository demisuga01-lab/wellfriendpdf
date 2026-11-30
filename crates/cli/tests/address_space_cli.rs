//! Engine children run under a 1 GiB address-space limit (`RLIMIT_AS`) on
//! hosts with many cores: the worker pool must fit in it, and the editor
//! commands must work.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::process::{Command, Stdio};

/// Run the CLI with `args` under `ulimit -v 1048576` (1 GiB), feeding `stdin`.
fn limited(args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("ulimit -v 1048576 && exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_wellfriendpdf"))
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn the_editor_commands_run_under_a_one_gib_address_space() {
    let dir = std::env::temp_dir().join(format!("wf-address-space-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut builder = wellfriendpdf_engine::PdfBuilder::new();
    builder.add_page(wellfriendpdf_engine::AuthorPageSize::custom(612.0, 792.0));
    let input = dir.join("in.pdf");
    std::fs::write(&input, builder.to_bytes().unwrap()).unwrap();
    let output = dir.join("out.pdf");
    let command = serde_json::json!({
        "input_path": input, "output_path": output, "font_dir": dir,
        "operations": { "version": 1, "operations": [
            { "op": "addShape", "page": 1, "shape": "rectangle", "rect": { "x": 72.0, "y": 72.0, "width": 100.0, "height": 50.0 }, "fill": { "r": 1.0, "g": 0.0, "b": 0.0 } }
        ] }
    });
    let (code, stdout, stderr) = limited(&["pdf-editor-apply"], &command.to_string());
    assert_eq!(code, 0, "stdout {stdout} stderr {stderr}");
    assert!(stdout.contains("\"SUCCESS\""), "{stdout}");
    assert!(std::fs::metadata(&output).unwrap().len() > 0);
    // image-document too.
    let raw = wellfriendpdf_engine::RawImage { width: 20, height: 10, channels: 3, bits_per_sample: 8, pixels: vec![90; 600] };
    let image = dir.join("in.png");
    std::fs::write(&image, wellfriendpdf_engine::ImageEncoder::encode_png(&raw).unwrap()).unwrap();
    let command = serde_json::json!({ "input_path": image, "output_path": dir.join("image.pdf"), "mime_type": "image/png" });
    let (code, stdout, stderr) = limited(&["image-document"], &command.to_string());
    assert_eq!(code, 0, "stdout {stdout} stderr {stderr}");
    // An explicit --threads still applies (and falls back rather than fails).
    let (code, _, stderr) = limited(&["--threads", "64", "info", input.to_str().unwrap()], "");
    assert_eq!(code, 0, "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}
