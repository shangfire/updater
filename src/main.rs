use clap::{Args, Parser, Subcommand};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::env;
use std::fs;
use std::fs::File;
use std::io::{Write, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;
use sysinfo::{System, ProcessesToUpdate};
use uuid::Uuid;
use std::time::{Duration, Instant};
use sevenz_rust::decompress_file;

/// 退出码定义
const EXIT_OK: i32 = 0;
const EXIT_OK_NO_UPDATE: i32 = 1;
const EXIT_OK_NEED_UPDATE: i32 = 2;
// const EXIT_UPDATE_FAILED: i32 = 3;
const EXIT_NETWORK_ERROR: i32 = 4;
const EXIT_PARSE_ERROR: i32 = 5;
// const EXIT_FILE_ERROR: i32 = 7;
const EXIT_OTHER_ERROR: i32 = 8;
const EXIT_COPY_SELF_ERROR: i32 = 9;

/// 命令行解析结构
#[derive(Parser, Debug)]
#[command(name = "updater")]
#[command(about = "A simple updater tool (check/update/check-update)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 检查是否有更新（根据 url 提供的固定 JSON 文件）
    Check(CheckArgs),

    /// 执行更新（普通更新：下载 zip 覆盖）
    Update(UpdateArgs),

    /// 先 check 再 update（如果需要）
    CheckUpdate(CheckUpdateArgs),
}

#[derive(Args, Debug)]
struct CheckArgs {
    /// 当前版本
    #[arg(long)]
    current_version: String,

    /// 指向 JSON 的 URL
    #[arg(long)]
    version_url: String,
}

#[derive(Args, Debug)]
struct UpdateArgs {
    /// 目标程序安装目录（覆盖到此目录）
    #[arg(long)]
    install_path: String,

    /// 主程序可执行文件路径（用于更新后启动）
    #[arg(long)]
    main_pe_path: String,

    /// 一个或多个 package url（zip）
    #[arg(long)]
    package_urls: Vec<String>,

    /// 内部使用，标记为 self worker
    #[arg(long, hide = true)]
    self_mode: bool,
}

#[derive(Args, Debug)]
struct CheckUpdateArgs {
    /// 当前版本
    #[arg(long)]
    current_version: String,

    /// 指向 JSON 的 URL
    #[arg(long)]
    version_url: String,

    /// 目标程序安装目录（覆盖到此目录）
    #[arg(long)]
    install_path: String,

    /// 内部使用，标记为 self worker
    #[arg(long, hide = true)]
    self_mode: bool,
}

/// 服务端 JSON 结构（简化）
#[derive(Deserialize, Debug)]
struct UpdateInfo {
    version: String,
    package_urls: Vec<String>,
    main_pe_path: String,
}

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Commands::Check(args) => {
            // 检查是否需要更新
            match do_check(&args.current_version, &args.version_url) {
                Ok(need_update) => {
                    if need_update.0 {
                        println!("Need update");
                        std::process::exit(EXIT_OK_NEED_UPDATE);
                    } else {
                        println!("Already up-to-date");
                        std::process::exit(EXIT_OK_NO_UPDATE);
                    }
                }
                Err(e) => {
                    eprintln!("check failed: {:?}", e);
                    std::process::exit(e);
                }
            }
        }
        Commands::Update(args) => {
            // 执行更新过程
            if !args.self_mode {
                // 如果不是 self worker，那么进行自更新：把自己复制到 temp，然后由 temp 执行真正的更新
                if let Err(e) = spawn_self_worker_with_same_args() {
                    eprintln!("failed to spawn self worker: {}", e);
                    std::process::exit(EXIT_COPY_SELF_ERROR);
                }
                // 原始进程退出，让复制进程做实际工作
                println!("拷贝自身到临时目录并启动，原始进程退出");
                std::process::exit(EXIT_OK);
            } else {
                // 已经是复制的进程了，执行更新流程
                match do_update(&args.install_path, &args.main_pe_path, &args.package_urls) {
                    Ok(_) => std::process::exit(EXIT_OK),
                    Err(code) => std::process::exit(code),
                }
            }
        }
        Commands::CheckUpdate(args) => {
            // 先检查再更新
            match do_check(&args.current_version, &args.version_url) {
                Ok(need_update) => {
                    if need_update.0 {
                        if !args.self_mode {
                            if let Err(e) = spawn_self_worker_with_same_args() {
                                eprintln!("failed to spawn self worker: {}", e);
                                std::process::exit(EXIT_COPY_SELF_ERROR);
                            }
                            println!("拷贝自身到临时目录并启动，原始进程退出");
                            std::process::exit(EXIT_OK);
                        } else {
                            match do_update(&args.install_path, &need_update.1.main_pe_path, &need_update.1.package_urls) {
                                Ok(_) => std::process::exit(EXIT_OK),
                                Err(code) => std::process::exit(code),
                            }
                        }
                    } else {
                        println!("Already up-to-date");
                        std::process::exit(EXIT_OK_NO_UPDATE);
                    }
                }
                Err(e) => {
                    eprintln!("check failed: {:?}", e);
                    std::process::exit(e);
                }
            }
        }
    };
}

/// 检查更新：下载 JSON 并比较版本
fn do_check(current: &str, url: &str) -> Result<(bool, UpdateInfo), i32> {
    // 1. 获取远程版本信息
    let info = fetch_update_info(url)?; // fetch 出错直接返回

    // 2. 比较版本
    let need = match compare_versions(current, &info.version) {
        Ok(need) => need,
        Err(e) => {
            eprintln!("version parse error: {}", e);
            return Err(EXIT_PARSE_ERROR);
        }
    };

    // 返回 (是否需要更新, 完整 UpdateInfo)
    Ok((need, info))
}

/// 从 url 下载并解析 JSON，返回 UpdateInfo
fn fetch_update_info(url: &str) -> Result<UpdateInfo, i32> {
    let client = Client::builder()
        .danger_accept_invalid_certs(false)
        .build()
        .map_err(|_| {
            eprintln!("failed to build http client");
            EXIT_OTHER_ERROR
        })?;

    let resp = client.get(url).send().map_err(|e| {
        eprintln!("network error while fetching update info: {}", e);
        EXIT_NETWORK_ERROR
    })?;

    if !resp.status().is_success() {
        eprintln!("bad status {} when fetching update info", resp.status());
        return Err(EXIT_NETWORK_ERROR);
    }

    let text = resp.text().map_err(|e| {
        eprintln!("failed to read response body: {}", e);
        EXIT_NETWORK_ERROR
    })?;

    let info: UpdateInfo = serde_json::from_str(&text).map_err(|e| {
        eprintln!("json parse error: {}", e);
        EXIT_PARSE_ERROR
    })?;

    Ok(info)
}

/// 比较版本号，返回 true 表示需要升级
fn compare_versions(current: &str, latest: &str) -> Result<bool, String> {
    let cur = parse_version_vec(current)?;
    let lat = parse_version_vec(latest)?;

    // 比较长度，补齐短的
    let max_len = cur.len().max(lat.len());
    let mut cur_padded = cur.clone();
    let mut lat_padded = lat.clone();

    cur_padded.resize(max_len, 0);
    lat_padded.resize(max_len, 0);

    // 按每一段比较
    for (a, b) in lat_padded.iter().zip(cur_padded.iter()) {
        if a > b { return Ok(true); }
        if a < b { return Ok(false); }
    }

    Ok(false) // 完全相等
}

/// 提取版本号为整数向量
fn parse_version_vec(v: &str) -> Result<Vec<i32>, String> {
    v.split('.')
        .map(|x| x.parse::<i32>()
            .map_err(|e| format!("invalid version component '{}': {}", x, e)))
        .collect()
}

/// 执行更新逻辑：下载所有 package_url（顺序），合并后解压并覆盖到 install_path
fn do_update(install_path: &str, main_pe_path : &str, package_urls: &[String]) -> Result<(), i32> {
    println!("开始更新. 安装路径={}, 安装包url={:?}", install_path, package_urls);

    // 检查package_urls是否为空
    if package_urls.is_empty() {
        eprintln!("no package urls provided");
        return Err(EXIT_OTHER_ERROR);
    }

    // 创建安装目录（如果不存在）
    if let Err(e) = fs::create_dir_all(install_path) {
        eprintln!("failed to create install directory: {}", e);
        return Err(EXIT_OTHER_ERROR);
    }

    // 杀死目标目录下的所有进程
    match kill_all_process_in_dir(install_path) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("{}", e);
            return Err(EXIT_OTHER_ERROR);
        }
    }

    // 在tmp目录创建工作文件夹
    let work_dir = create_tmp_work_dir();

    // 下载所有分卷
    let mut download_paths: Vec<PathBuf> = Vec::new();
    for url in package_urls {
        let filename = url.split('/').last().unwrap();
        let out_path = work_dir.join(filename);
        download_paths.push(out_path.clone());
        download_with_progress(url, &out_path)?;
    }

    // 取基础名称
    let first_name = package_urls[0].split('/').last().unwrap();
    let base_name = first_name
        .rsplitn(2, '.')   // 从右边开始分成 2 段
        .nth(1)            // 取倒数第二段，也就是最后一个 '.' 前的内容
        .unwrap_or(first_name);  // 如果没有 '.' 则取整个文件名

    // 合并分卷
    let merged_zip = merge_zip_parts(&work_dir, base_name, download_paths);

    // 解压文件到目录
    let unzip_dir = work_dir.join("unzipped");
    unzip_file(&merged_zip, &unzip_dir)?;

    // 覆盖到安装目录
    overwrite_dir(&unzip_dir, &PathBuf::from(install_path))?;

    println!("更新完成");

    // 清理工作目录
    println!("清理工作目录 {:?}", work_dir);
    let _ = fs::remove_dir_all(work_dir);

    // 启动主程序
    let main_pe_full_path = PathBuf::from(install_path).join(main_pe_path).to_str().unwrap().to_string();
    launch_exe(&main_pe_full_path);
    
    Ok(())
}

/// 从 URL 下载到指定文件路径
fn download_with_progress(url: &str, out_path: &PathBuf) -> Result<(), i32> {
    println!("开始下载: {}", url);

    let client = Client::builder()
        .timeout(Duration::from_secs(60)) // total timeout
        .build()
        .map_err(|_| {
            eprintln!("Network error");
            EXIT_NETWORK_ERROR
        })?;

    let mut resp = client
        .get(url)
        .send()
        .map_err(|_| {
            eprintln!("Network error");
            EXIT_NETWORK_ERROR
        })?;

    if !resp.status().is_success() {
        return Err(EXIT_NETWORK_ERROR);
    }

    let total = resp.content_length().unwrap_or(0);
    let mut file = File::create(out_path).map_err(|_| {
            eprintln!("failed to build http client");
            EXIT_OTHER_ERROR
        })?;

    let mut downloaded: u64 = 0;
    let mut buffer = [0u8; 8192];
    let mut next_report = 10;

    // ---- Enhanced network safety ----
    let mut last_progress_time = Instant::now();
    let mut last_downloaded = 0;

    let stall_timeout = Duration::from_secs(200); // 20 seconds no progress => fail
    let read_timeout = Duration::from_secs(100);  // each read cannot exceed 10s

    loop {
        // enforce per-read timeout
        let before = Instant::now();
        let n = match resp.read(&mut buffer) {
            Ok(n) => n,
            Err(_) => return Err(EXIT_NETWORK_ERROR),
        };
        let after = Instant::now();

        // read timeout detection
        if after.duration_since(before) > read_timeout {
            return Err(EXIT_NETWORK_ERROR);
        }

        if n == 0 {
            break; // done
        }

        file.write_all(&buffer[..n]).map_err(|_| {
            eprintln!("Network error");
            EXIT_NETWORK_ERROR
        })?;
        downloaded += n as u64;

        // ---- Stall detection ----
        if downloaded == last_downloaded {
            if last_progress_time.elapsed() > stall_timeout {
                return Err(EXIT_NETWORK_ERROR);
            }
        } else {
            last_downloaded = downloaded;
            last_progress_time = Instant::now();
        }

        // ---- progress printing every 10% ----
        if total > 0 {
            let percent = (downloaded * 100 / total) as i32;
            if percent >= next_report {
                println!("下载进度: {}%", percent);
                next_report += 10;
            }
        }
    }

    println!("下载完成: {:?}", out_path);
    Ok(())
}

/// 合并 zip 分卷文件
fn merge_zip_parts(work_dir: &PathBuf, base_name: &str, parts: Vec<PathBuf>) -> PathBuf {
    println!("合并分卷...");

    let merged = work_dir.join(base_name);
    let mut out = File::create(&merged).expect("cannot create merged zip");
    
    for part_path in parts {
        let mut part = File::open(&part_path)
            .unwrap_or_else(|_| panic!("missing part {:?}", part_path));

        let mut buf = Vec::new();
        part.read_to_end(&mut buf).unwrap();
        out.write_all(&buf).unwrap();
    }

    println!("合并完成: {:?}", merged);
    merged
}

/// 将 zip bytes 解压到目标目录
fn unzip_file(archive_path: &PathBuf, out_dir: &PathBuf) -> Result<(), i32> {
   println!("解压文件: {:?}", archive_path);

    // 提前确保输出目录存在
    if let Err(_) = std::fs::create_dir_all(out_dir) {
        eprintln!("failed to create out dir");
        return Err(EXIT_OTHER_ERROR);
    }

    // sevenz_rust 解压
    if let Err(e) = decompress_file(archive_path, out_dir) {
        eprintln!("Extract failed: {}", e);
        return Err(EXIT_OTHER_ERROR);
    }

    println!("解压完成。");
    Ok(())
}

/// 递归复制目录内容（覆盖已有文件）
fn overwrite_dir(src: &PathBuf, dst: &PathBuf) -> Result<(), i32> {
    println!("覆盖文件到安装目录...");

    for entry in walkdir::WalkDir::new(src) {
        let entry = entry.map_err(|_| {eprintln!("failed to build http client");EXIT_OTHER_ERROR})?;
        let path = entry.path();
        let rel = path.strip_prefix(src).unwrap();
        let target = dst.join(rel);

        if path.is_dir() {
            fs::create_dir_all(&target).map_err(|_| {eprintln!("failed to build http client");EXIT_OTHER_ERROR})?;
        } else {
            fs::copy(path, &target).map_err(|_| {eprintln!("failed to build http client");EXIT_OTHER_ERROR})?;
            println!("已复制 {}", rel.display());
        }
    }

    println!("覆盖完成。");
    Ok(())
}

/// 启动程序
fn launch_exe(exe: &str) {
    println!("启动程序: {}", exe);

    let _ = Command::new(exe).spawn()
        .map_err(|e| println!("Failed to launch main exe: {}", e));
}

/// 将当前可执行文件复制到 temp 并用 self-mode 标记后运行（避免被占用）
fn spawn_self_worker_with_same_args() -> Result<(), String> {
    let current_path = env::current_exe().map_err(|e| format!("current_exe failed: {}", e))?;
    let tmpdir = tempdir().map_err(|e| format!("tempdir failed: {}", e))?;
    // 目标路径为tmp路径+原始文件名
    let tmp_path = tmpdir.path().join(
        current_path
            .file_name()
            .ok_or("invalid current exe filename")?,
    );

    // 如果当前已经在tmp路径下，则返回
    if current_path == tmp_path {
        return Ok(());
    }

    // 尝试杀死tmp目录下同名进程
    kill_processes_in_path(tmp_path.to_str().ok_or("invalid current exe path")?).map_err(|e| format!("kill processes failed: {}", e))?;
    
    // 复制自身
    fs::copy(&current_path, &tmp_path).map_err(|e| format!("copy self failed: {}", e))?;

    // 传递相同的命令行参数（跳过 program name）
    let args: Vec<String> = env::args().skip(1).collect();

    // 在新进程加上环境变量 UPDATER_SELF=1，以示 worker
    let mut cmd = Command::new(&tmp_path);
    cmd.args(&args);
    cmd.arg("--self-mode");

    // 非阻塞启动新进程
    cmd.spawn().map_err(|e| format!("spawn worker failed: {}", e))?;
    Ok(())
}

/// 检查进程是否在指定目录下
fn is_process_in_directory(process_path: &Path, target_dir: &Path) -> bool {
    // 获取进程可执行文件的规范路径
    if let Ok(canonical_exe) = fs::canonicalize(process_path) {
        // 检查是否以目标目录开头
        canonical_exe.starts_with(target_dir)
    } else {
        // 如果无法获取规范路径，使用字符串比较
        process_path.starts_with(target_dir)
    }
}

/// 获取进程的可执行文件路径
fn get_process_exe_path(process: &sysinfo::Process) -> Option<PathBuf> {
    // 尝试不同方法获取可执行文件路径
    process.exe().map(PathBuf::from).or_else(|| {
        // 如果无法直接获取，尝试从命令行解析
        process.cmd().get(0).map(|s| PathBuf::from(s))
    })
}

/// 杀死目标目录下所有pe文件进程
fn kill_all_process_in_dir(target_dir: &str) -> Result<(), String> {
    let target_dir_ = Path::new(target_dir);
    
    // 检查路径是否存在
    if !target_dir_.exists() {
        return Err(format!("路径不存在: {}", target_dir));
    }
    
    if !target_dir_.is_dir() {
        return Err(format!("目标路径不是目录: {}", target_dir));
    }

    // 获取目标目录的规范路径
    let canonical_path = fs::canonicalize(target_dir)
        .map_err(|e| format!("获取规范路径失败: {}", e))?;
    
    // 初始化系统信息
    let mut sys = System::new_all();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    
    let mut killed_count = 0;
    
    // 遍历所有进程
    for (pid, process) in sys.processes() {
        // 获取进程的可执行文件路径
        if let Some(exe_path) = get_process_exe_path(process) {
            // 检查进程是否在目标目录下
            if is_process_in_directory(&exe_path, &canonical_path) {
                println!(
                    "安装目录下进程正在运行，尝试关闭: PID={}, 名称={:?}, 路径={}",
                    pid,
                    process.name(),
                    exe_path.display()
                );
                
                // 尝试杀死进程
                if process.kill() {
                    killed_count += 1;
                } else {
                    // 无法杀死进程，报错并返回
                    return Err(format!("关闭进程失败 PID={}", pid));
                }
            }
        }
    }
    
    println!("成功杀死 {} 个进程", killed_count);
    Ok(())
}

/// 杀死目标路径进程
fn kill_processes_in_path(target_path: &str) -> Result<(), i32> {
    let mut sys = System::new_all();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    
    // 遍历所有进程
    for (pid, process) in sys.processes() {
        // 获取进程的可执行文件路径
        if let Some(exe_path) = get_process_exe_path(process) {
            // 检查进程是否是目标路径
            if exe_path == PathBuf::from(target_path) {
                println!(
                    "Killing process: PID={}, Name={:?}, Path={}",
                    pid,
                    process.name(),
                    exe_path.display()
                );
                
                // 尝试杀死进程
                if !process.kill() {
                    eprintln!("Warning: Unable to kill process PID={}", pid);
                }
            }
        }
    }

    Ok(())
}

/// 在临时目录创建工作目录
fn create_tmp_work_dir() -> PathBuf {
    // e.g. C:\Users\xx\AppData\Local\Temp
    let base = std::env::temp_dir();

    // Create UUID sub-folder
    let id = Uuid::new_v4().to_string();
    // let id = "updater_workdir";
    let workdir = base.join(id);

    fs::create_dir_all(&workdir).expect("failed to create work dir");

    println!("工作目录已创建: {:?}", workdir);
    workdir
}