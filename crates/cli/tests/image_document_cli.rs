//! `wellfriendpdf image-document`: the server side of the browser's
//! `imageDocument`, byte for byte the same PDF, and `render -d 72` gives
//! the image's pixel size back.

use std::io::Write;
use std::process::{Command, Stdio};

fn png(width: u32, height: u32) -> Vec<u8> {
    let pixels: Vec<u8> = (0..width * height).flat_map(|i| [(i % 251) as u8, (i % 13 * 19) as u8, 200, if i % 7 == 0 { 128 } else { 255 }]).collect();
    let raw = wellfriendpdf_engine::RawImage { width, height, channels: 4, bits_per_sample: 8, pixels };
    wellfriendpdf_engine::ImageEncoder::encode_png(&raw).unwrap()
}

fn run(command: &serde_json::Value) -> (i32, serde_json::Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wellfriendpdf"))
        .arg("image-document")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(command.to_string().as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    (output.status.code().unwrap_or(-1), serde_json::from_slice(&output.stdout).unwrap())
}

#[test]
fn the_cli_writes_the_same_pdf_as_the_library_and_renders_back_to_the_pixel_size() {
    let dir = std::env::temp_dir().join(format!("wf-image-document-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let image = png(123, 45);
    let input = dir.join("in.png");
    std::fs::write(&input, &image).unwrap();
    let output = dir.join("out.pdf");
    let (code, envelope) = run(&serde_json::json!({ "input_path": input, "output_path": output, "mime_type": "image/png" }));
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["status"], "SUCCESS");
    assert_eq!(envelope["result"]["width"], 123);
    assert_eq!(envelope["result"]["height"], 45);
    let written = std::fs::read(&output).unwrap();
    // Deterministic: the library (what the browser build calls) makes the same bytes, every time.
    let library = wellfriendpdf_editor::image_document::image_document(&image, "image/png").unwrap();
    assert_eq!(written, library);
    assert_eq!(library, wellfriendpdf_editor::image_document::image_document(&image, "image/png").unwrap());
    assert_eq!(envelope["result"]["outputBytes"], written.len());
    // The argument form writes the same bytes.
    let argued = dir.join("argued.pdf");
    let status = Command::new(env!("CARGO_BIN_EXE_wellfriendpdf"))
        .args(["image-document", input.to_str().unwrap(), "-o", argued.to_str().unwrap(), "--mime-type", "image/png"])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(std::fs::read(&argued).unwrap(), written);
    // Rendering at 72 dpi gives the image's pixel size.
    let engine = wellfriendpdf_engine::ContentEngine::open_bytes(written).unwrap();
    let raw = engine.render_page(1, 72).unwrap().into_raw_image();
    assert_eq!((raw.width, raw.height), (123, 45));
    // An existing output and a non-image are refused in the envelope.
    let (code, envelope) = run(&serde_json::json!({ "input_path": input, "output_path": output, "mime_type": "image/png" }));
    assert_eq!((code, envelope["status"].as_str()), (2, Some("ERROR")));
    let text = dir.join("note.txt");
    std::fs::write(&text, b"not an image").unwrap();
    let (code, envelope) = run(&serde_json::json!({ "input_path": text, "output_path": dir.join("x.pdf"), "mime_type": "text/plain" }));
    assert_eq!(code, 2);
    assert_eq!(envelope["code"], "PDF_EDITOR_IMAGE_REFUSED");
    let _ = std::fs::remove_dir_all(&dir);
}
