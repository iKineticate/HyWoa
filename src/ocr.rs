//! OCR support for screenshot translation.
//!
//! The model is compiled into the executable, but the ONNX Runtime sessions are
//! created only in a short-lived `--ocr-worker` child process.  The UI process
//! therefore never keeps the OCR engine (or its recognition buffers) resident.

use std::env;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Instant;

use image::GenericImageView;
use paddleocr_rs_onnx::{OcrEngine, OrderBy};
use serde::{Deserialize, Serialize};

const WORKER_FLAG: &str = "--ocr-worker";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static DET_MODEL: &[u8] = include_bytes!("../ocr-models/ppocrv6-small/det/inference.onnx");
static REC_MODEL: &[u8] = include_bytes!("../ocr-models/ppocrv6-small/rec/inference.onnx");
static CHARACTER_DICT: &[u8] = include_bytes!("../ocr-models/ppocrv6-small/rec/dict.txt");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrRegion {
    pub text: String,
    pub confidence: f32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OcrPayload {
    pub text: String,
    pub regions: Vec<OcrRegion>,
    pub width: u32,
    pub height: u32,
    pub engine_init_ms: f64,
    pub ocr_ms: f64,
}

pub fn is_worker_invocation() -> bool {
    env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(WORKER_FLAG))
}

fn read_stdin_image() -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read OCR image from stdin: {error}"))?;
    if bytes.is_empty() {
        return Err("OCR input image is empty".to_string());
    }
    Ok(bytes)
}

fn worker_main() -> Result<(), String> {
    let args: Vec<OsString> = env::args_os().skip(2).collect();
    if args.len() != 1 || args[0] != "--stdin" {
        return Err("usage: hywoa.exe --ocr-worker --stdin".to_string());
    }

    let image_bytes = read_stdin_image()?;
    let image = image::load_from_memory(&image_bytes)
        .map_err(|error| format!("decode OCR image: {error}"))?;
    let (width, height) = image.dimensions();

    let init_start = Instant::now();
    let engine = OcrEngine::new(DET_MODEL, REC_MODEL, CHARACTER_DICT)
        .map_err(|error| format!("create OCR engine: {error}"))?;
    let engine_init_ms = init_start.elapsed().as_secs_f64() * 1000.0;

    let ocr_start = Instant::now();
    let blocks = engine
        .recognize_all(&image, OrderBy::Horizontal)
        .map_err(|error| format!("recognize image: {error}"))?;
    let ocr_ms = ocr_start.elapsed().as_secs_f64() * 1000.0;

    let regions: Vec<OcrRegion> = blocks
        .into_iter()
        .filter_map(|block| {
            let text = block.text.trim().to_string();
            if text.is_empty() {
                return None;
            }
            Some(OcrRegion {
                text,
                confidence: block.confidence,
                x: block.x,
                y: block.y,
                width: block.width,
                height: block.height,
            })
        })
        .collect();
    let text = regions
        .iter()
        .map(|region| region.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let payload = OcrPayload {
        text,
        regions,
        width,
        height,
        engine_init_ms,
        ocr_ms,
    };
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &payload)
        .map_err(|error| format!("encode OCR result: {error}"))?;
    stdout
        .write_all(b"\n")
        .map_err(|error| format!("write OCR result: {error}"))?;
    stdout
        .flush()
        .map_err(|error| format!("flush OCR result: {error}"))?;
    Ok(())
}

/// Entry point for `hywoa.exe --ocr-worker --stdin`.
pub fn run_worker() -> i32 {
    match worker_main() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("OCR worker failed: {error}");
            1
        }
    }
}

/// Runs the embedded OCR engine in a short-lived child process of this exe.
pub fn recognize_bmp_in_subprocess(bmp: &[u8]) -> Result<OcrPayload, String> {
    let exe = env::current_exe().map_err(|error| format!("locate HyWoA executable: {error}"))?;
    let mut child = Command::new(exe)
        .arg(WORKER_FLAG)
        .arg("--stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("start OCR worker: {error}"))?;

    {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "OCR worker stdin is unavailable".to_string())?;
        stdin
            .write_all(bmp)
            .map_err(|error| format!("send image to OCR worker: {error}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait for OCR worker: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("OCR worker exited with {}", output.status)
        } else {
            stderr
        });
    }
    serde_json::from_slice::<OcrPayload>(&output.stdout)
        .map_err(|error| format!("parse OCR worker result: {error}"))
}
