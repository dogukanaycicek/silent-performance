//! Game detection. A program counts as a game when it runs from a game library folder (Steam, Epic,
//! GOG, Xbox app) or when the user added it by hand. Library games are identified by their install
//! folder, so a game's launcher, the game itself and its helpers all count as the same game.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// Folders in game libraries that are not games (install folder names, lower case). The user can
/// still change this per program.
const NOT_GAMES_BY_DEFAULT: [&str; 6] = [
    "lossless scaling",
    "wallpaper_engine",
    "steamworks shared",
    "steam controller configs",
    "steamvr",
    // The Xbox app's cloud save folder inside XboxGames.
    "gamesave",
];

/// `DRIVE_FIXED` from GetDriveTypeW: only local disks are searched for Xbox games.
const DRIVE_FIXED: u32 = 3;

/// A game: its install folder (library games) or program file (added by hand) and its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    pub path: String,
    pub name: String,
    pub manual: bool,
}

/// Lower case with backslashes and no trailing backslash, for comparing paths.
pub fn normalize(path: &str) -> String {
    path.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// True for library programs that are tools rather than games, such as Lossless Scaling.
pub fn not_a_game_by_default(path: &str) -> bool {
    let path = normalize(path);
    let folder = path.rsplit('\\').next().unwrap_or_default();
    NOT_GAMES_BY_DEFAULT.contains(&folder)
}

/// The games found in the library folders on this PC, sorted by name.
pub fn scan_libraries() -> Vec<Game> {
    let mut games: Vec<Game> = steam_games()
        .into_iter()
        .chain(epic_games())
        .chain(gog_games())
        .chain(xbox_games())
        .filter(|(path, _)| path.is_dir())
        .map(|(path, name)| Game { path: path.to_string_lossy().into_owned(), name, manual: false })
        .collect();
    games.sort_by_key(|g| g.name.to_lowercase());
    games.dedup_by_key(|g| normalize(&g.path));
    games
}

/// Library games and the ones added by hand, ready for matching running programs.
#[derive(Debug, Default)]
pub struct GameIndex {
    games: Vec<(String, Game)>,
}

impl GameIndex {
    pub fn new(games: impl IntoIterator<Item = Game>) -> Self {
        let mut games: Vec<(String, Game)> = games.into_iter().map(|g| (normalize(&g.path), g)).collect();
        games.sort_by_key(|(_, g)| g.name.to_lowercase());
        let mut seen = std::collections::HashSet::new();
        games.retain(|(key, _)| seen.insert(key.clone()));
        Self { games }
    }

    pub fn games(&self) -> impl Iterator<Item = &Game> {
        self.games.iter().map(|(_, g)| g)
    }

    /// The game a running program belongs to: a game added by hand by its exact path, otherwise the
    /// deepest install folder that contains it. A game added by hand also covers the programs in
    /// subfolders of its own folder: Unreal Engine games are started from a small program that
    /// launches the real one from `<Game>\Binaries\Win64` (VALORANT.exe and
    /// ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe, for one). Other programs next to it
    /// do not count. Between equally deep folders, the game added by hand wins.
    pub fn game_of(&self, program: &str) -> Option<&Game> {
        let program = normalize(program);
        let inside = |folder: &str| {
            program.len() > folder.len() && program.starts_with(folder) && program.as_bytes()[folder.len()] == b'\\'
        };
        let mut best: Option<((usize, bool), &Game)> = None;
        for (key, game) in &self.games {
            let score = if game.manual {
                let folder = key.rsplit_once('\\').map_or("", |(folder, _)| folder);
                let in_subfolder = !folder.is_empty()
                    && inside(folder)
                    && program[folder.len() + 1..].contains('\\');
                match program == *key {
                    true => Some((usize::MAX, true)),
                    false => in_subfolder.then_some((folder.len(), true)),
                }
            } else {
                inside(key).then_some((key.len(), false))
            };
            if let Some(score) = score {
                if best.is_none_or(|(s, _)| score > s) {
                    best = Some((score, game));
                }
            }
        }
        best.map(|(_, g)| g)
    }
}

/// Lists running programs by full path. Paths are looked up once per process and cached.
#[derive(Debug, Default)]
pub struct ProcessWatcher {
    /// Process id → (program file name, full path if it could be read).
    known: HashMap<u32, (String, Option<String>)>,
}

impl ProcessWatcher {
    /// Full paths of the programs running now (those whose path could be read).
    pub fn running(&mut self) -> Vec<String> {
        let mut current = HashMap::with_capacity(self.known.len());
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Vec::new() };
            let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let pid = entry.th32ProcessID;
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                // A reused process id with a different program name is a new process.
                let path = match self.known.remove(&pid) {
                    Some((known_name, path)) if known_name == name => path,
                    _ => process_path(pid),
                };
                current.insert(pid, (name, path));
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
        self.known = current;
        self.known.values().filter_map(|(_, path)| path.clone()).collect()
    }

    /// The processes seen by the last [`Self::running`] call: id, program file name and full path.
    pub fn processes(&self) -> impl Iterator<Item = (u32, &str, Option<&str>)> {
        self.known.iter().map(|(&pid, (name, path))| (pid, name.as_str(), path.as_deref()))
    }
}

/// Full path of the program running as process `pid`.
pub fn process_path(pid: u32) -> Option<String> {
    if pid <= 4 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);
        result.ok()?;
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }
}

/// What happened to the game being followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GameEvent {
    Started(String),
    Ended(String),
}

/// A game counts as closed only after this many polls (5 s apart) without any of its programs
/// (a launcher can close shortly before the game itself starts).
const END_AFTER_POLLS: u32 = 2;

/// Follows one game at a time: which game started and when it ended.
#[derive(Debug, Default)]
pub struct GameTracker {
    active: Option<String>,
    missing_polls: u32,
}

impl GameTracker {
    /// The game being followed (normalized path).
    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// One poll with the games running now (normalized paths, not-a-game programs left out).
    pub fn tick(&mut self, running: &[String]) -> Option<GameEvent> {
        match &self.active {
            Some(key) if running.contains(key) => {
                self.missing_polls = 0;
                None
            }
            Some(_) => {
                self.missing_polls += 1;
                if self.missing_polls >= END_AFTER_POLLS { self.end_now() } else { None }
            }
            None => {
                let key = running.first()?.clone();
                self.active = Some(key.clone());
                self.missing_polls = 0;
                Some(GameEvent::Started(key))
            }
        }
    }

    /// Stops following the current game right away (e.g. it was marked as not a game).
    pub fn end_now(&mut self) -> Option<GameEvent> {
        self.missing_polls = 0;
        self.active.take().map(GameEvent::Ended)
    }
}

// --- Library folders ---

fn steam_games() -> Vec<(PathBuf, String)> {
    let Some(steam) = reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath") else { return Vec::new() };
    let steam = PathBuf::from(steam.replace('/', "\\"));
    let mut libraries = vec![steam.clone()];
    if let Ok(text) = fs::read_to_string(steam.join(r"steamapps\libraryfolders.vdf")) {
        libraries.extend(vdf_values(&text, "path").map(PathBuf::from));
    }
    libraries.sort_by_key(|p| normalize(&p.to_string_lossy()));
    libraries.dedup_by_key(|p| normalize(&p.to_string_lossy()));

    let mut games = Vec::new();
    for library in libraries {
        let apps = library.join("steamapps");
        let names = steam_names(&apps);
        let Ok(entries) = fs::read_dir(apps.join("common")) else { continue };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let folder = entry.file_name().to_string_lossy().into_owned();
            let name = names.get(&folder.to_lowercase()).cloned().unwrap_or(folder);
            games.push((entry.path(), name));
        }
    }
    games
}

/// Install folder (lower case) → store name, from Steam's app manifests.
fn steam_names(apps: &std::path::Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Ok(entries) = fs::read_dir(apps) else { return names };
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().to_lowercase();
        if !(file.starts_with("appmanifest_") && file.ends_with(".acf")) {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else { continue };
        if let (Some(name), Some(folder)) = (vdf_values(&text, "name").next(), vdf_values(&text, "installdir").next()) {
            names.insert(folder.to_lowercase(), name);
        }
    }
    names
}

fn epic_games() -> Vec<(PathBuf, String)> {
    let Some(dir) = crate::paths::program_data().map(|p| p.join(r"Epic\EpicGamesLauncher\Data\Manifests")) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("item")))
        .filter_map(|e| {
            let text = fs::read_to_string(e.path()).ok()?;
            let path = json_string(&text, "InstallLocation")?;
            let name = json_string(&text, "DisplayName").unwrap_or_else(|| folder_name(&path));
            Some((PathBuf::from(path), name))
        })
        .collect()
}

fn gog_games() -> Vec<(PathBuf, String)> {
    const BASE: &str = r"SOFTWARE\WOW6432Node\GOG.com\Games";
    reg_subkeys(HKEY_LOCAL_MACHINE, BASE)
        .into_iter()
        .filter_map(|id| {
            let key = format!(r"{BASE}\{id}");
            let path = reg_string(HKEY_LOCAL_MACHINE, &key, "path")?;
            let name = reg_string(HKEY_LOCAL_MACHINE, &key, "gameName").unwrap_or_else(|| folder_name(&path));
            Some((PathBuf::from(path), name))
        })
        .collect()
}

/// The Xbox app installs PC games into `<drive>:\XboxGames\<game>`.
fn xbox_games() -> Vec<(PathBuf, String)> {
    let drives = unsafe { GetLogicalDrives() };
    let mut games = Vec::new();
    for (bit, letter) in ('A'..='Z').enumerate() {
        if drives & (1 << bit) == 0 {
            continue;
        }
        let root = HSTRING::from(format!("{letter}:\\"));
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
            continue;
        }
        let Ok(entries) = fs::read_dir(format!(r"{letter}:\XboxGames")) else { continue };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                games.push((entry.path(), entry.file_name().to_string_lossy().into_owned()));
            }
        }
    }
    games
}

fn folder_name(path: &str) -> String {
    path.replace('/', "\\").trim_end_matches('\\').rsplit('\\').next().unwrap_or(path).to_string()
}

// --- Small parsers for launcher files ---

/// Reads one quoted string at the start of `text` (after spaces), handling `\\` and `\"`.
/// Returns the string and the rest of the text.
fn take_quoted(text: &str) -> Option<(String, &str)> {
    let text = text.trim_start();
    let mut chars = text.strip_prefix('"')?.char_indices();
    let mut value = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                if let Some((_, next)) = chars.next() {
                    value.push(next);
                }
            }
            '"' => return Some((value, &text[i + 2..])),
            _ => value.push(c),
        }
    }
    None
}

/// Values of `"key"  "value"` lines in a Valve KeyValues (VDF/ACF) file.
fn vdf_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = String> + 'a {
    text.lines().filter_map(move |line| {
        let (first, rest) = take_quoted(line)?;
        if !first.eq_ignore_ascii_case(key) {
            return None;
        }
        take_quoted(rest).map(|(value, _)| value)
    })
}

/// The string value of `"key": "value"` in a JSON text (enough for Epic's manifest files).
fn json_string(text: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\"");
    let start = text.find(&pattern)? + pattern.len();
    let rest = text[start..].trim_start().strip_prefix(':')?;
    take_quoted(rest).map(|(value, _)| value)
}

// --- Registry ---

fn reg_string(root: HKEY, subkey: &str, value: &str) -> Option<String> {
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    let mut size = 0u32;
    unsafe {
        if RegGetValueW(root, &subkey, &value, RRF_RT_REG_SZ, None, None, Some(&mut size as *mut u32)) != ERROR_SUCCESS {
            return None;
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        if RegGetValueW(
            root,
            &subkey,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size as *mut u32),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        Some(String::from_utf16_lossy(&buffer[..len]))
    }
}

fn reg_subkeys(root: HKEY, subkey: &str) -> Vec<String> {
    let mut key = HKEY::default();
    let mut names = Vec::new();
    unsafe {
        if RegOpenKeyExW(root, &HSTRING::from(subkey), None, KEY_READ, &mut key) != ERROR_SUCCESS {
            return names;
        }
        for index in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, index, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) != ERROR_SUCCESS {
                break;
            }
            names.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        let _ = RegCloseKey(key);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(path: &str, manual: bool) -> Game {
        Game { path: path.into(), name: folder_name(path), manual }
    }

    #[test]
    fn programs_belong_to_their_install_folder() {
        let index = GameIndex::new([
            game(r"D:\SteamLibrary\steamapps\common\Cyberpunk 2077", false),
            game(r"D:\SteamLibrary\steamapps\common\Cyberpunk 2077 Tools", false),
            game(r"C:\Games\Other\other.exe", true),
        ]);
        let of = |p: &str| index.game_of(p).map(|g| g.name.clone());
        assert_eq!(of(r"D:\SteamLibrary\steamapps\common\Cyberpunk 2077\bin\x64\Cyberpunk2077.exe").as_deref(), Some("Cyberpunk 2077"));
        assert_eq!(of(r"d:/steamlibrary/STEAMAPPS/common/cyberpunk 2077/REDprelauncher.exe").as_deref(), Some("Cyberpunk 2077"));
        assert_eq!(of(r"D:\SteamLibrary\steamapps\common\Cyberpunk 2077 Tools\tool.exe").as_deref(), Some("Cyberpunk 2077 Tools"));
        assert_eq!(of(r"C:\Games\Other\other.exe").as_deref(), Some("other.exe"));
        assert_eq!(of(r"C:\Games\Other\helper.exe"), None, "not the programs next to one added by hand");
        assert_eq!(of(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"), None);
    }

    #[test]
    fn a_game_added_by_hand_covers_the_program_it_starts() {
        let index = GameIndex::new([
            game(r"C:\Riot Games\VALORANT\live\VALORANT.exe", true),
            game(r"C:\Program Files (x86)\Steam\steamapps\common\Other", false),
            game(r"C:\Program Files (x86)\Steam\steamapps\common\Other\Other.exe", true),
        ]);
        let of = |p: &str| index.game_of(p).map(|g| g.path.clone());
        let valorant = Some(r"C:\Riot Games\VALORANT\live\VALORANT.exe");
        assert_eq!(of(r"C:\Riot Games\VALORANT\live\VALORANT.exe").as_deref(), valorant);
        assert_eq!(of(r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe").as_deref(), valorant);
        assert_eq!(of(r"C:\Riot Games\VALORANT\live\UnrealCEFSubProcess.exe"), None);
        assert_eq!(of(r"C:\Riot Games\Riot Client\RiotClientServices.exe"), None);
        // The one added by hand wins over the library folder it lies in.
        let other = Some(r"C:\Program Files (x86)\Steam\steamapps\common\Other\Other.exe");
        assert_eq!(of(r"C:\Program Files (x86)\Steam\steamapps\common\Other\Other\Binaries\Win64\Other-Win64-Shipping.exe").as_deref(), other);
    }

    #[test]
    fn tools_are_not_games_by_default() {
        assert!(not_a_game_by_default(r"D:\SteamLibrary\steamapps\common\Lossless Scaling"));
        assert!(not_a_game_by_default(r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\"));
        assert!(!not_a_game_by_default(r"D:\SteamLibrary\steamapps\common\Cyberpunk 2077"));
    }

    #[test]
    fn reads_steam_and_epic_files() {
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\SteamLibrary\"\n\t}\n}";
        let paths: Vec<String> = vdf_values(vdf, "path").collect();
        assert_eq!(paths, [r"C:\Program Files (x86)\Steam", r"D:\SteamLibrary"]);
        let acf = "\"AppState\"\n{\n\t\"name\"\t\t\"Counter-Strike 2\"\n\t\"installdir\"\t\t\"Counter-Strike Global Offensive\"\n}";
        assert_eq!(vdf_values(acf, "name").next().as_deref(), Some("Counter-Strike 2"));
        let item = "{\n\t\"DisplayName\": \"Fortnite\",\n\t\"InstallLocation\": \"C:\\\\Program Files\\\\Epic Games\\\\Fortnite\",\n}";
        assert_eq!(json_string(item, "InstallLocation").as_deref(), Some(r"C:\Program Files\Epic Games\Fortnite"));
        assert_eq!(json_string(item, "DisplayName").as_deref(), Some("Fortnite"));
    }

    #[test]
    fn follows_one_game_and_waits_before_ending() {
        let mut tracker = GameTracker::default();
        let cyberpunk = vec!["cyberpunk".to_string()];
        assert_eq!(tracker.tick(&[]), None);
        assert_eq!(tracker.tick(&cyberpunk), Some(GameEvent::Started("cyberpunk".into())));
        assert_eq!(tracker.tick(&cyberpunk), None);
        // The launcher closed and the game has not started yet: not ended so soon.
        for _ in 0..(END_AFTER_POLLS - 1) {
            assert_eq!(tracker.tick(&[]), None);
        }
        assert_eq!(tracker.tick(&cyberpunk), None, "came back in time");
        for _ in 0..(END_AFTER_POLLS - 1) {
            assert_eq!(tracker.tick(&[]), None);
        }
        assert_eq!(tracker.tick(&[]), Some(GameEvent::Ended("cyberpunk".into())));
        assert_eq!(tracker.active(), None);
    }

    #[test]
    fn lists_the_games_on_this_pc() {
        // Prints what the scan finds here; run with `cargo test games -- --nocapture`.
        for game in scan_libraries() {
            println!("{} — {}", game.name, game.path);
        }
    }
}
