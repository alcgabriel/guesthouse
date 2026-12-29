//! `guesthouse-exec-agent`, which runs the host's commands and copies in a guest. It is built with the
//! app's own programs and lies beside them, and goes into a guest with the scripts that set it up there
//! (`setup/guest/exec-agent.sh`): on the driver image, the AMD image and the install's seed. A build
//! without it makes images without it, and those scripts then leave it out.

use super::store_loader::use_usual_loader;
use crate::context::Context;
use crate::failure::Result;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Its name here, and among the scripts in a guest.
pub const PROGRAM: &str = "guesthouse-exec-agent";
const RUNS_FOR_ALL: u32 = 0o755;

/// The program, if this build of the app has it.
pub fn program(context: &Context) -> Option<PathBuf> {
    Some(context.paths.binary(PROGRAM)).filter(|program| program.is_file())
}

/// Puts it among a guest's scripts in `folder`, if there is one. One from NixOS needs the guest's loader.
pub(super) fn copy_to(folder: &Path, program: Option<&Path>) -> Result<()> {
    let Some(program) = program else { return Ok(()) };
    let mut bytes = fs::read(program)?;
    use_usual_loader(&mut bytes);
    let target = folder.join(PROGRAM);
    fs::write(&target, bytes)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(RUNS_FOR_ALL))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn it_is_found_beside_the_apps_programs_and_runs_wherever_it_is_put() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.paths.binaries = scratch.path("bin");
        let folder = scratch.path("setup");
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(program(&context), None);
        copy_to(&folder, None).unwrap();
        assert!(!folder.join(PROGRAM).exists());

        // As a host with a umask of 077 unpacked it.
        let built = scratch.write(&format!("bin/{PROGRAM}"), "the program");
        fs::set_permissions(&built, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(program(&context).as_ref(), Some(&built));
        copy_to(&folder, Some(&built)).unwrap();
        let copy = folder.join(PROGRAM);
        assert_eq!(fs::read(&copy).unwrap(), b"the program");
        assert_eq!(fs::metadata(copy).unwrap().permissions().mode() & 0o777, RUNS_FOR_ALL);
    }
}
