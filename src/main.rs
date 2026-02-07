use eframe::egui;
use eframe::egui::ColorImage;
use pdfium_render::prelude::*;
use regex::Regex;
use rfd::FileDialog;
use std::collections::HashMap;
use std::io::Write;
use std::process::{Child, Command, Stdio}; // Needed for writeln!

fn main() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 900.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Context OS - Audio Enabled",
        options,
        Box::new(|_cc| Box::new(ContextApp::new())),
    )
}

// --- DATA STRUCTURES ---
#[derive(Clone, Debug)]
#[allow(dead_code)]
struct ExtractedData {
    category: String,
    value: String,
}

#[derive(PartialEq, Debug)]
enum ScaleMode {
    FitPage,
    FitWidth,
    Custom,
}

struct ContextApp {
    pdfium: Box<Pdfium>,
    // SAFETY FIX: No more static document reference. We store the path and reload on demand.
    pdf_path: Option<std::path::PathBuf>,

    // TTS: PowerShell Process
    #[allow(dead_code)]
    tts_process: Child,
    tts_input: Option<std::process::ChildStdin>,
    is_paused: bool,

    current_page: u16,
    total_pages: u16,

    // View State
    texture: Option<egui::TextureHandle>,
    text_on_page: String,
    scale_mode: ScaleMode,
    zoom: f32,

    // Summary State
    summary_title: String,
    summary_points: Vec<String>,
    summary_keywords: Vec<String>,

    // Extraction Results
    data: Vec<ExtractedData>,
}

impl ContextApp {
    fn new() -> Self {
        let bind = Pdfium::bind_to_library("pdfium.dll")
            .or_else(|_| Pdfium::bind_to_system_library())
            .expect("CRITICAL: pdfium.dll not found. Please put it in the project root.");

        // Init PowerShell for TTS
        let child_result = Command::new("powershell")
            .arg("-NoProfile")
            .arg("-Command")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn();

        let (child, mut stdin) = match child_result {
            Ok(mut c) => {
                let s = c.stdin.take().expect("Failed to open stdin");
                (c, s)
            }
            Err(e) => {
                println!("CRITICAL: Failed to spawn PowerShell: {}", e);
                panic!("PowerShell spawn failed: {}", e);
            }
        };

        // Initialize Speech Object
        if let Err(e) = writeln!(stdin, "Add-Type -AssemblyName System.Speech;") {
            println!("TTS Init Error 1: {}", e);
        }
        if let Err(e) = writeln!(
            stdin,
            "$s = New-Object System.Speech.Synthesis.SpeechSynthesizer;"
        ) {
            println!("TTS Init Error 2: {}", e);
        }
        if let Err(e) = writeln!(stdin, "$s.Rate = 0;") {
            println!("TTS Init Error 3: {}", e);
        }

        println!("TTS System Initialized via PowerShell.");

        Self {
            pdfium: Box::new(Pdfium::new(bind)),
            pdf_path: None,
            tts_process: child,
            tts_input: Some(stdin),
            is_paused: false,
            current_page: 0,
            total_pages: 0,
            texture: None,
            text_on_page: String::new(),
            scale_mode: ScaleMode::FitPage,
            zoom: 1.0,
            summary_title: String::new(),
            summary_points: Vec::new(),
            summary_keywords: Vec::new(),
            data: Vec::new(),
        }
    }

    fn open_pdf(&mut self, ctx: &egui::Context) {
        if let Some(path) = FileDialog::new().add_filter("PDF", &["pdf"]).pick_file() {
            let mut page_count = 0;
            // SCOPE 1: Load briefly to get page count
            if let Ok(doc) = self.pdfium.load_pdf_from_file(&path, None) {
                page_count = doc.pages().len();
            }
            // doc is dropped here. self.pdfium is free.

            if page_count > 0 {
                self.pdf_path = Some(path);
                self.total_pages = page_count;
                self.current_page = 0;
                self.render_page(ctx);
            }
        }
    }

    fn render_page(&mut self, ctx: &egui::Context) {
        if let Some(path) = &self.pdf_path {
            let mut image_to_update: Option<ColorImage> = None;

            // SCOPE 2: Load locally, extract data, then DROP doc immediately.
            if let Ok(doc) = self.pdfium.load_pdf_from_file(path, None) {
                if let Ok(page) = doc.pages().get(self.current_page) {
                    // 1. Get Text
                    self.text_on_page = page.text().map(|t| t.all()).unwrap_or_default();

                    // 2. Render Image
                    let config = PdfRenderConfig::new()
                        .set_target_width(((1200.0 * self.zoom) as u16).into()) // Use Zoom
                        .rotate_if_landscape(PdfPageRenderRotation::None, true);

                    if let Ok(bmp) = page.render_with_config(&config) {
                        let w = bmp.width() as usize;
                        let h = bmp.height() as usize;
                        let bytes = bmp.as_raw_bytes();

                        let mut rgba = Vec::with_capacity(bytes.len());
                        for chunk in bytes.chunks(4) {
                            if chunk.len() >= 4 {
                                rgba.extend_from_slice(&[chunk[2], chunk[1], chunk[0], chunk[3]]);
                            }
                        }
                        image_to_update = Some(ColorImage::from_rgba_unmultiplied([w, h], &rgba));
                    }
                }
            }

            // 3. Update Texture (if we got an image)
            if let Some(img) = image_to_update {
                if let Some(texture) = &mut self.texture {
                    texture.set(img, egui::TextureOptions::LINEAR);
                } else {
                    self.texture =
                        Some(ctx.load_texture("page_texture", img, egui::TextureOptions::LINEAR));
                }
            }

            // 4. Run Logic (Safe now)
            self.run_regex();
            self.summarize_page();
        }
    }

    fn summarize_page(&mut self) {
        self.summary_title = self
            .text_on_page
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Untitled")
            .trim()
            .to_string();

        let lines: Vec<&str> = self
            .text_on_page
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();

        // Detect Page Type
        let digit_ending_count = lines
            .iter()
            .filter(|l| l.chars().last().map_or(false, |c| c.is_numeric()))
            .count();
        let is_toc = !lines.is_empty() && (digit_ending_count as f32 / lines.len() as f32) > 0.3;

        self.summary_points.clear();

        if is_toc {
            for line in lines.iter().take(20) {
                let cleaned: String = line
                    .chars()
                    .take_while(|c| *c != '.' || line.find('.').unwrap_or(0) > 5)
                    .collect();
                if cleaned.trim().len() > 5 {
                    self.summary_points.push(cleaned.trim().to_string());
                }
            }
        } else {
            let full_text = self.text_on_page.replace("\r\n", " ").replace('\n', " ");
            self.summary_points = full_text
                .split(". ")
                .filter(|s| s.trim().len() > 20)
                .take(10)
                .map(|s| {
                    if s.trim().ends_with('.') {
                        s.trim().to_string()
                    } else {
                        format!("{}.", s.trim())
                    }
                })
                .collect();
        }

        if self.summary_points.is_empty() {
            self.summary_points
                .push("No detailed text found.".to_string());
        }

        // Keywords
        let stop_words = [
            "the", "and", "of", "to", "a", "in", "is", "that", "for", "it",
        ];
        let mut counts = HashMap::new();
        for word in self.text_on_page.split_whitespace() {
            let clean = word
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>();
            if clean.len() > 3 && !stop_words.contains(&clean.as_str()) {
                *counts.entry(clean).or_insert(0) += 1;
            }
        }
        let mut sorted: Vec<_> = counts.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1));
        self.summary_keywords = sorted
            .into_iter()
            .take(5)
            .map(|(w, _)| w.to_uppercase())
            .collect();
    }

    fn run_regex(&mut self) {
        self.data.clear();
        let re_proper = Regex::new(r"\b[A-Z][a-z]+\b").unwrap();
        let common = ["The", "And", "For", "With", "This", "That"];
        let mut found_names = Vec::new();
        for cap in re_proper.captures_iter(&self.text_on_page) {
            let word = cap[0].to_string();
            if !found_names.contains(&word) && !common.contains(&word.as_str()) && word.len() > 2 {
                found_names.push(word);
            }
        }
        if self.summary_keywords.len() < 3 {
            for name in found_names.iter().take(3) {
                self.summary_keywords.push(name.to_uppercase());
            }
        }
    }

    // --- TTS FUNCTIONS (PowerShell) ---
    fn speak_text(&mut self) {
        println!("speak_text called. Is Paused: {}", self.is_paused);
        if self.is_paused {
            // Resume
            if let Some(stdin) = &mut self.tts_input {
                println!("Sending command: $s.Resume()");
                if let Err(e) = writeln!(stdin, "$s.Resume();") {
                    println!("TTS Resume Error: {}", e);
                }
            }
            self.is_paused = false;
        } else {
            // New Speak
            let text = self
                .text_on_page
                .replace("'", "''")
                .replace("\"", " ")
                .replace("\n", " ")
                .replace("\r", " ");

            if text.trim().is_empty() {
                println!("TTS: No text to speak.");
                return;
            }

            println!(
                "TTS: Sending SpeakAsync command for text length: {}",
                text.len()
            );

            if let Some(stdin) = &mut self.tts_input {
                let cmds = [
                    "$s.Resume();",
                    "$s.SpeakAsyncCancelAll();",
                    &format!("$s.SpeakAsync('{}');", text),
                ];

                for cmd in cmds {
                    if let Err(e) = writeln!(stdin, "{}", cmd) {
                        println!("TTS Write Error: {}", e);
                    }
                }
            } else {
                println!("TTS Error: Stdin is None!");
            }
            self.is_paused = false;
        }
    }

    fn pause_speaking(&mut self) {
        if let Some(stdin) = &mut self.tts_input {
            writeln!(stdin, "$s.Pause();").ok();
        }
        self.is_paused = true;
    }

    fn fully_stop_speaking(&mut self) {
        if let Some(stdin) = &mut self.tts_input {
            writeln!(stdin, "$s.Resume();").ok(); // Must resume to cancel
            writeln!(stdin, "$s.SpeakAsyncCancelAll();").ok();
        }
        self.is_paused = false;
    }
}

impl eframe::App for ContextApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("📂 Open PDF").clicked() {
                    self.fully_stop_speaking();
                    self.open_pdf(ctx);
                }
                ui.separator();
                // Zoom
                let mut changed = false;
                if ui
                    .radio_value(&mut self.scale_mode, ScaleMode::FitPage, "Fit Page")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .radio_value(&mut self.scale_mode, ScaleMode::FitWidth, "Fit Width")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .radio_value(&mut self.scale_mode, ScaleMode::Custom, "Zoom")
                    .changed()
                {
                    changed = true;
                }

                if self.scale_mode == ScaleMode::Custom {
                    if ui
                        .add(egui::Slider::new(&mut self.zoom, 0.1..=3.0).text("x"))
                        .changed()
                    {
                        changed = true;
                    }
                }

                if changed {
                    self.render_page(ctx);
                }
                ui.separator();
                // Nav
                if self.total_pages > 0 {
                    ui.label(format!("{} / {}", self.current_page + 1, self.total_pages));
                    if ui.button("⬅").clicked() && self.current_page > 0 {
                        self.current_page -= 1;
                        self.fully_stop_speaking();
                        self.render_page(ctx);
                    }
                    if ui.button("➡").clicked() && self.current_page < self.total_pages - 1 {
                        self.current_page += 1;
                        self.fully_stop_speaking();
                        self.render_page(ctx);
                    }
                }
                ui.separator();
                // TTS
                let label = if self.is_paused {
                    "⏯️ RESUME"
                } else {
                    "🗣️ READ PAGE"
                };
                if ui.button(label).clicked() {
                    self.speak_text();
                }
                if ui.button("⏸️ PAUSE").clicked() {
                    self.pause_speaking();
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::SidePanel::right("summary_panel")
                .resizable(true)
                .default_width(300.0)
                .show_inside(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.heading("At A Glance");
                        ui.separator();
                        ui.label(egui::RichText::new(&self.summary_title).strong().size(18.0));
                        ui.add_space(5.0);

                        // Tags
                        ui.horizontal_wrapped(|ui| {
                            for tag in &self.summary_keywords {
                                ui.label(
                                    egui::RichText::new(tag)
                                        .background_color(egui::Color32::from_gray(60))
                                        .color(egui::Color32::WHITE),
                                );
                            }
                        });
                        ui.separator();

                        // Points
                        for point in &self.summary_points {
                            ui.label(format!("• {}", point));
                            ui.add_space(2.0);
                        }
                    });
                });

            egui::CentralPanel::default().show_inside(ui, |ui| {
                if let Some(tex) = &self.texture {
                    egui::ScrollArea::both().show(ui, |ui| {
                        ui.image((tex.id(), tex.size_vec2()));
                    });
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label("Open a PDF to begin.");
                    });
                }
            });
        });
    }
}
