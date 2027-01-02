//! Who holds a long-held lock (issue #5287). The holder writes its process
//! id into the lock file, so a refusal can name it. The kernel's lock alone
//! decides who holds it: the id only tells a person where to look.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

/// Name this process in the lock file it has just locked. A file that cannot
/// be written only leaves the refusal without a name, so it is no error.
pub fn record(mut file: &File) {
    let _: io::Result<()> = file
        .set_len(0)
        .and_then(|()| writeln!(file, "{}", std::process::id()));
}

/// ` (process N)` for a refusal; nothing when the file names nobody.
pub fn words(lock: &Path) -> String {
    let text = std::fs::read_to_string(lock).unwrap_or_default();
    let pid = text.trim().parse::<u32>();
    pid.map(|pid| format!(" (process {pid})"))
        .unwrap_or_default()
}
