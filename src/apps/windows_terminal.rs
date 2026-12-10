//! Windows Terminal windows: their tabs, and the launch that reopens one. Each tab's pseudo console has a hidden
//! top-level window owned by the Windows Terminal window holding the tab, and that window belongs to the tab's shell
//! process.

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetClassNameW, GetWindow, GetWindowThreadProcessId,
};
use windows::core::BOOL;

use crate::apps::{self, Kind, perusal, quoted};
use crate::error::Error;
use crate::model::{ExePath, Owner, Tab};
use crate::plan::{Key, Launch, Start, TabKey};
use crate::process::Processes;
use crate::process_parameters;

pub const PROCESS_NAME: &str = "WindowsTerminal";
/// WindowsTerminal.exe is packaged and cannot be started, but its wt.exe alias on PATH can.
const LAUNCHER: &str = "wt.exe";
const PSEUDO_CONSOLE: &str = "PseudoConsoleWindow";

/// A tab's shell and the Windows Terminal window it sits in.
#[derive(PartialEq, Debug)]
pub struct TabShell {
    pub window: isize,
    pub pid: u32,
}

/// The tabs of the Windows Terminal window `handle`, among `tab_shells`, oldest first.
pub fn saved_tabs(
    processes: &Processes,
    tab_shells: &[TabShell],
    handle: isize,
) -> Result<Vec<Tab>, Error> {
    let pids: Vec<u32> = tab_shells
        .iter()
        .filter(|tab| tab.window == handle)
        .map(|tab| tab.pid)
        .collect();
    processes
        .started(&pids)?
        .into_iter()
        .map(|process| {
            let is_shell_tab = process.executable_path.as_ref().is_some_and(|path| {
                apps::kind_of(&apps::program_name(path.as_str())) == Kind::Shell
            });
            Ok(Tab {
                cwd: match is_shell_tab {
                    true => process_parameters::cwd(process.pid)?,
                    false => None,
                },
                profile_id: process_parameters::variable(process.pid, "WT_PROFILE_ID")?,
                perusal: match process
                    .executable_path
                    .as_ref()
                    .is_some_and(perusal::reopens_in)
                {
                    true => perusal::running_in(processes, process.pid)?,
                    false => None,
                },
                program: process.executable_path,
                command_line: process.command_line,
            })
        })
        .collect()
}

/// The key of a Windows Terminal window, by who runs it and its tabs.
pub fn key(owner: &Owner, tabs: &[Tab]) -> Key {
    Key::WindowsTerminal {
        owner: owner.clone(),
        tabs: tabs
            .iter()
            .map(|tab| TabKey {
                executable_path: tab.program.clone(),
                cwd: tab.cwd.clone(),
            })
            .collect(),
    }
}

/// Reopens a Windows Terminal window holding `tabs`.
pub fn launch(owner: &Owner, tabs: &[Tab]) -> Launch {
    Launch {
        owner: owner.clone(),
        program: ExePath::new(LAUNCHER.to_string()),
        arguments: launch_arguments(tabs),
        start: Start::Detached,
    }
}

/// wt.exe arguments opening one new window holding `tabs`. A shell tab runs its program alone, or with the perusal it
/// ran, so a tab opened to run one command does not run it again. A tab with neither program nor command line is left
/// out. A tab given a command line without `-p` gets no profile's colors or font, so each names the profile it had.
fn launch_arguments(tabs: &[Tab]) -> String {
    let opened: Vec<String> = tabs
        .iter()
        .filter_map(|tab| {
            let command = match (tab.program.as_ref(), tab.command_line.as_deref()) {
                (Some(path), _)
                    if apps::kind_of(&apps::program_name(path.as_str())) == Kind::Shell =>
                {
                    // A Store shell's path names one package version, which the next update removes, so it
                    // starts by its program name through the app execution alias on PATH.
                    let shell = match path.is_packaged() {
                        true => apps::program_name(path.as_str()),
                        false => path.to_string(),
                    };
                    match &tab.perusal {
                        Some(perusal) => {
                            format!("\"{shell}\" {}", perusal::shell_arguments(perusal))
                        }
                        None => format!("\"{shell}\""),
                    }
                }
                (_, Some(command_line)) => command_line.to_string(),
                (Some(path), None) => format!("\"{path}\""),
                (None, None) => return None,
            };
            let folder = tab
                .cwd
                .as_deref()
                .map(|cwd| format!("-d {} ", quoted(cwd)))
                .unwrap_or_default();
            let profile = tab
                .profile_id
                .as_deref()
                .map(|id| format!("-p \"{id}\" "))
                .unwrap_or_default();
            // wt.exe splits its arguments into subcommands at every bare ;
            Some(format!("new-tab {profile}{folder}{command}").replace(';', r"\;"))
        })
        .collect();
    match opened.is_empty() {
        true => "-w new".to_string(),
        false => format!("-w new {}", opened.join(" ; ")),
    }
}

/// Every pseudo console window owned by another window, so the consoles of other hosts are left out.
pub fn tab_shells() -> Result<Vec<TabShell>, Error> {
    let mut tabs: Vec<TabShell> = Vec::new();
    // SAFETY: `collect_tab` reads lparam as the `tabs` it points to, which outlives the call.
    unsafe { EnumWindows(Some(collect_tab), LPARAM(&raw mut tabs as isize)) }.map_err(
        |source| Error::Os {
            call: "EnumWindows",
            context: "finding the Windows Terminal tabs".to_string(),
            source,
        },
    )?;
    Ok(tabs)
}

unsafe extern "system" fn collect_tab(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `tab_shells` passes a live `Vec<TabShell>` as lparam, and EnumWindows calls back on its thread.
    let tabs = unsafe { &mut *(lparam.0 as *mut Vec<TabShell>) };
    let mut class = [0u16; 64];
    // SAFETY: the buffer is a live local array, and its length bounds the write.
    let length = unsafe { GetClassNameW(hwnd, &mut class) };
    let is_pseudo_console = class
        .get(..usize::try_from(length).unwrap_or_default())
        .is_some_and(|name| String::from_utf16_lossy(name) == PSEUDO_CONSOLE);
    if !is_pseudo_console {
        return BOOL(1);
    }
    // SAFETY: takes the handle EnumWindows passed, by value.
    let Ok(owner) = (unsafe { GetWindow(hwnd, GW_OWNER) }) else {
        return BOOL(1);
    };
    let mut pid = 0;
    // SAFETY: `pid` is a live local the call writes once.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != 0 {
        tabs.push(TabShell {
            window: owner.0 as isize,
            pid,
        });
    }
    BOOL(1)
}
