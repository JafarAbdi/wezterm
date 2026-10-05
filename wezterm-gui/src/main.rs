// Don't create a new standard console window when launched from the windows GUI.
#![cfg_attr(not(test), windows_subsystem = "windows")]

fn main() {
    std::env::remove_var("OSC7577_TOKEN");
    wezterm_gui::desktop::main()
}
