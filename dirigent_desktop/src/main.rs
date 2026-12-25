// A release build on Windows is a GUI app: no console window next to it (it logs to its
// file). Debug builds keep theirs for the stderr log.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    dirigent_desktop::main();
}
