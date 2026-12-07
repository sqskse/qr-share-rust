use clap::Parser;
use local_ip_address::list_afinet_netifas;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static CURRENT_SERVER: Mutex<Option<Arc<Server>>> = Mutex::new(None);

#[derive(Parser)]
#[command(version, about = "Share files over local network with a QR code")]
struct Cli {
    /// Port to listen on
    #[arg(short, long)]
    port: Option<u16>,

    /// Skip IP prompt and use this address
    #[arg(long)]
    ip: Option<String>,
}

struct MenuState {
    ip: Option<String>,
    files: Arc<Mutex<Vec<PathBuf>>>,
    port: u16,
    upload_dir: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    let port = cli.port.unwrap_or(8080);
    let upload_dir = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("download");

    let mut state = MenuState {
        ip: cli.ip,
        files: Arc::new(Mutex::new(Vec::new())),
        port,
        upload_dir,
    };

    ctrlc::set_handler(|| {
        let has_server = CURRENT_SERVER
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if has_server {
            SHUTDOWN.store(true, Ordering::SeqCst);
            if let Ok(g) = CURRENT_SERVER.lock() {
                if let Some(s) = g.as_ref() {
                    s.unblock();
                }
            }
        } else {
            println!("\nBye.");
            std::process::exit(0);
        }
    })
    .expect("Failed to install Ctrl+C handler");

    loop {
        print_menu(&state);
        let choice = match read_line() {
            Some(s) => s,
            None => {
                println!("Bye.");
                return;
            }
        };
        match choice.as_str() {
            "1" => prompt_ip_choice(&mut state),
            "2" => add_files_interactive(&state.files),
            "3" => run_server(&state),
            "4" => {
                println!("Bye.");
                return;
            }
            "" => continue,
            other => println!("Invalid choice: {}", other),
        }
    }
}

fn read_line() -> Option<String> {
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(line.trim().to_string()),
        Err(_) => None,
    }
}

fn print_menu(state: &MenuState) {
    let ip_str = state.ip.clone().unwrap_or_else(|| "(not set)".to_string());
    let files_count = state.files.lock().unwrap().len();
    println!();
    println!("=== qrshare ===");
    println!("IP:    {}", ip_str);
    println!("Files: {}", files_count);
    println!();
    println!("1. Select IP");
    println!("2. Add files");
    println!("3. Start server (show QR)");
    println!("4. Exit");
    print!("> ");
    std::io::stdout().flush().ok();
}

fn prompt_ip_choice(state: &mut MenuState) {
    let choices = list_ip_choices();
    if choices.is_empty() {
        println!("No network interfaces found.");
        return;
    }
    println!();
    println!("Select network interface:");
    for (i, (name, ip)) in choices.iter().enumerate() {
        println!("  {})  {:<16}  [{}]", i + 1, ip.to_string(), name);
    }
    print!("Enter number [default 1]: ");
    std::io::stdout().flush().ok();
    let line = read_line().unwrap_or_default();
    let idx = if line.is_empty() {
        0
    } else {
        match line.parse::<usize>() {
            Ok(n) if n >= 1 && n <= choices.len() => n - 1,
            _ => {
                println!("Invalid, using 1");
                0
            }
        }
    };
    let ip = choices[idx].1.to_string();
    println!("IP set to {}", ip);
    state.ip = Some(ip);
}

fn list_ip_choices() -> Vec<(String, std::net::Ipv4Addr)> {
    let ifaces = match list_afinet_netifas() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<(String, std::net::Ipv4Addr)> = Vec::new();
    for (name, ip) in ifaces {
        if let IpAddr::V4(v4) = ip {
            if v4.is_loopback() || v4.is_link_local() {
                continue;
            }
            out.push((name, v4));
        }
    }
    out.sort_by_key(|(_, v4)| {
        let o = v4.octets();
        if o[0] == 192 && o[1] == 168 {
            0
        } else if o[0] == 10 {
            1
        } else if o[0] == 172 && (16..=31).contains(&o[1]) {
            3
        } else if o[0] == 25 || o[0] == 26 {
            4
        } else {
            2
        }
    });
    out
}

fn add_files_interactive(files: &Arc<Mutex<Vec<PathBuf>>>) {
    loop {
        {
            let guard = files.lock().unwrap();
            if !guard.is_empty() {
                println!();
                println!("Current files:");
                for (i, f) in guard.iter().enumerate() {
                    println!("  {}. {}", i + 1, f.display());
                }
            }
        }
        println!();
        println!("Enter path to add (empty or 5 - done, 0 - clear list):");
        print!("> ");
        std::io::stdout().flush().ok();

        let input = match read_line() {
            Some(s) => s,
            None => return,
        };
        if input == "5" || input.is_empty() {
            return;
        }
        if input == "0" {
            files.lock().unwrap().clear();
            println!("List cleared.");
            continue;
        }
        let path = PathBuf::from(input.trim_matches('"').trim_matches('\''));
        if !path.exists() {
            println!("Not found: {}", path.display());
            continue;
        }
        let expanded = expand(vec![path]);
        if expanded.is_empty() {
            println!("No files found.");
            continue;
        }
        let count = expanded.len();
        let mut added = 0;
        {
            let mut guard = files.lock().unwrap();
            for f in expanded {
                if !guard.contains(&f) {
                    guard.push(f);
                    added += 1;
                }
            }
        }
        println!("Added {} file(s).", added);
        if added < count {
            println!("{} already in the list.", count - added);
        }
    }
}

fn expand(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            if let Ok(rd) = fs::read_dir(&p) {
                for e in rd.flatten() {
                    let ep = e.path();
                    if ep.is_file() {
                        out.push(ep);
                    }
                }
            }
        } else if p.is_file() {
            out.push(p);
        } else {
            eprintln!("Skipping (not found): {}", p.display());
        }
    }
    out
}

fn run_server(state: &MenuState) {
    let ip = match &state.ip {
        Some(i) => i.clone(),
        None => match list_ip_choices().first() {
            Some((_, v4)) => {
                println!("IP not selected, using {}", v4);
                v4.to_string()
            }
            None => {
                println!("No network interfaces found. Select IP manually (option 1).");
                return;
            }
        },
    };
    let url = format!("http://{}:{}", ip, state.port);

    let server = match Server::http(format!("0.0.0.0:{}", state.port)) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("Failed to bind 0.0.0.0:{}: {}", state.port, e);
            return;
        }
    };

    if let Err(e) = fs::create_dir_all(&state.upload_dir) {
        eprintln!("Cannot create upload dir {}: {}", state.upload_dir.display(), e);
        return;
    }

    println!();
    println!("URL: {}", url);
    println!();
    qr2term::print_qr(&url).expect("Failed to render QR");
    println!();
    if state.files.lock().map(|f| f.is_empty()).unwrap_or(true) {
        println!("No files selected - the phone page will only show the upload form.");
    }
    println!("Uploads go to: {}", state.upload_dir.display());
    println!("Press Ctrl+C to stop server and return to menu.");
    println!();
    std::io::stdout().flush().ok();

    SHUTDOWN.store(false, Ordering::SeqCst);
    *CURRENT_SERVER.lock().unwrap() = Some(server.clone());

    let files = Arc::clone(&state.files);
    let upload_dir = state.upload_dir.clone();

    for mut request in server.incoming_requests() {
        let is_get = matches!(request.method(), Method::Get);
        let is_post = matches!(request.method(), Method::Post);
        let req_url = request.url().to_string();
        println!("Request: {:?} {} from {:?}", request.method(), req_url, request.remote_addr());

        let response: Response<Box<dyn Read + Send>> = if is_get && req_url == "/" {
            let guard = files.lock().unwrap();
            serve_index(&guard[..], true)
        } else if is_get && req_url.starts_with("/download/") {
            let guard = files.lock().unwrap();
            handle_download(&guard[..], &req_url)
        } else if is_post && req_url == "/upload" {
            handle_upload(&mut request, &files, &upload_dir)
        } else {
            text_response(404, "Not found")
        };
        let _ = request.respond(response);
    }

    *CURRENT_SERVER.lock().unwrap() = None;
    SHUTDOWN.store(false, Ordering::SeqCst);
    println!();
    println!("Server stopped. Back to menu.");
}

fn serve_index(files: &[PathBuf], allow_upload: bool) -> Response<Box<dyn Read + Send>> {
    let mut html = String::from(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Share</title></head>\
         <body style=\"font-family:sans-serif;max-width:640px;margin:20px auto;padding:0 16px\">",
    );
    if allow_upload {
        html.push_str(
            "<h2>Upload</h2>\
             <form action=\"/upload\" method=\"post\" enctype=\"multipart/form-data\" style=\"margin:10px 0\">\
             <input type=\"file\" name=\"file\" multiple> \
             <button type=\"submit\" style=\"margin-left:8px\">Send</button>\
             </form>",
        );
    }
    html.push_str("<h2>Files</h2><ul>");
    if files.is_empty() {
        html.push_str("<li style=\"color:#888\">No files yet.</li>");
    } else {
        for path in files {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                html.push_str(&format!(
                    "<li style=\"margin:8px 0\"><a href=\"/download/{}\">{}</a> \
                     <span style=\"color:#888\">({})</span></li>",
                    percent_encode(name),
                    escape_html(name),
                    human_size(size)
                ));
            }
        }
    }
    html.push_str("</ul></body></html>");

    let bytes = html.into_bytes();
    let len = bytes.len();
    Response::new(
        StatusCode(200),
        vec![Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap()],
        Box::new(Cursor::new(bytes)) as Box<dyn Read + Send>,
        Some(len),
        None,
    )
}

fn handle_download(files: &[PathBuf], url: &str) -> Response<Box<dyn Read + Send>> {
    let raw_name = match url.strip_prefix("/download/") {
        Some(s) => s,
        None => return text_response(404, "Not found"),
    };
    let name = match percent_decode(raw_name) {
        Some(n) => n,
        None => return text_response(400, "Bad request"),
    };
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return text_response(403, "Forbidden");
    }
    let found = files
        .iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name.as_str()));
    let path = match found {
        Some(p) => p,
        None => return text_response(404, "Not found"),
    };
    let f = match File::open(path) {
        Ok(f) => f,
        Err(_) => return text_response(500, "Cannot open file"),
    };
    let len = f.metadata().ok().map(|m| m.len() as usize);
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let cd = content_disposition(&name);
    let ct = match Header::from_bytes(&b"Content-Type"[..], mime.as_ref().as_bytes()) {
        Ok(h) => h,
        Err(_) => return text_response(500, "Bad content type"),
    };
    let cd_h = match Header::from_bytes(&b"Content-Disposition"[..], cd.as_bytes()) {
        Ok(h) => h,
        Err(_) => return text_response(500, "Bad content disposition"),
    };
    Response::new(
        StatusCode(200),
        vec![ct, cd_h],
        Box::new(f) as Box<dyn Read + Send>,
        len,
        None,
    )
}

fn handle_upload(
    request: &mut Request,
    files: &Arc<Mutex<Vec<PathBuf>>>,
    upload_dir: &Path,
) -> Response<Box<dyn Read + Send>> {
    let ct = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Content-Type"))
        .map(|h| h.value.as_str().to_string());
    let ct = match ct {
        Some(c) => c,
        None => return text_response(400, "Missing Content-Type"),
    };
    let boundary = match extract_boundary(&ct) {
        Some(b) => b,
        None => return text_response(400, "Missing boundary"),
    };

    let saved = {
        let mut mp = multipart::server::Multipart::with_body(request.as_reader(), boundary);
        parse_to_files_streaming(&mut mp, upload_dir)
    };

    let saved = match saved {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Upload failed: {}", e);
            return text_response(500, "Upload failed");
        }
    };

    if saved.is_empty() {
        return text_response(400, "No files in upload");
    }

    let mut guard = files.lock().unwrap();
    for path in &saved {
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        println!("Received: {} ({})", path.display(), human_size(size));
        guard.push(path.clone());
    }
    drop(guard);

    Response::new(
        StatusCode(303),
        vec![Header::from_bytes(&b"Location"[..], &b"/"[..]).unwrap()],
        Box::new(Cursor::new(Vec::<u8>::new())) as Box<dyn Read + Send>,
        Some(0),
        None,
    )
}

fn parse_to_files_streaming<R: Read>(
    mp: &mut multipart::server::Multipart<R>,
    dir: &Path,
) -> std::io::Result<Vec<PathBuf>> {
    let _ = fs::create_dir_all(dir);
    let mut saved = Vec::new();
    loop {
        match mp.read_entry() {
            Ok(Some(mut field)) => {
                let filename = match field.headers.filename.clone() {
                    Some(f) => f,
                    None => continue,
                };
                let clean = sanitize_filename(&filename);
                let mut target = dir.join(&clean);
                let mut counter = 1;
                while target.exists() {
                    let stem = Path::new(&clean)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file")
                        .to_string();
                    let ext = Path::new(&clean)
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| format!(".{}", s))
                        .unwrap_or_default();
                    target = dir.join(format!("{} ({}){}", stem, counter, ext));
                    counter += 1;
                }
                let mut f = fs::File::create(&target)?;
                std::io::copy(&mut field.data, &mut f)?;
                saved.push(target);
            }
            Ok(None) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(saved)
}

fn sanitize_filename(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let name = name.trim_start_matches('.');
    let name = name.replace(['\0', '\r', '\n'], "");
    let name = name.trim();
    // Windows silently drops trailing dots and spaces, which could
    // produce an unexpected or empty file name.
    let name = name.trim_end_matches(['.', ' ']);
    if name.is_empty() {
        return "upload.bin".to_string();
    }
    // Reserved device names (CON, NUL, COM1, ...) cannot be created as files.
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        format!("_{}", name)
    } else {
        name.to_string()
    }
}

fn extract_boundary(ct: &str) -> Option<String> {
    for part in ct.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("boundary=") {
            return Some(rest.trim_matches('"').to_string());
        }
    }
    None
}

fn content_disposition(name: &str) -> String {
    let ascii_fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii() && c != '"' && c != '\\' && c != '\r' && c != '\n' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        ascii_fallback,
        percent_encode(name)
    )
}

fn text_response(status: u16, text: &str) -> Response<Box<dyn Read + Send>> {
    let bytes = text.as_bytes().to_vec();
    let len = bytes.len();
    Response::new(
        StatusCode(status),
        vec![Header::from_bytes(&b"Content-Type"[..], &b"text/plain; charset=utf-8"[..]).unwrap()],
        Box::new(Cursor::new(bytes)) as Box<dyn Read + Send>,
        Some(len),
        None,
    )
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn human_size(n: u64) -> String {
    const K: u64 = 1024;
    if n < K {
        format!("{} B", n)
    } else if n < K * K {
        format!("{:.1} KB", n as f64 / K as f64)
    } else if n < K * K * K {
        format!("{:.1} MB", n as f64 / (K * K) as f64)
    } else {
        format!("{:.1} GB", n as f64 / (K * K * K) as f64)
    }
}