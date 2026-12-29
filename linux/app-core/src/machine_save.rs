//! Saving a machine's settings: what an app's copy changed goes onto the file as it is now, so a change made
//! meanwhile by the command line or a task stays.
//!
//! Every save has the lock on the settings' file, and a removal holds it from its first look to its end, so
//! nobody changes a machine that is being removed.
//!
//! The lock is on the file itself, which every process that can change it has. A save puts a new file in its
//! place, so one that got the lock on a file that has gone since looks again. An app from before this takes
//! none, which is why a machine's folder is looked at once more when it has left the library.

use crate::context::Context;
use crate::disk_image::hold::has_no_locks;
use crate::failure::{Failure, Result};
use crate::machine::{Kind, MACHINE_FILE, Machine, SettingsChanges, load};
use crate::own_files;
use crate::settings::write_json;
use crate::which_machine::WhichMachine;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Whoever holds the settings looks at a few files. This is for one that hangs.
const LOCK_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
const LOCK_POLL: Duration = Duration::from_millis(5);

/// Every field changed from `before` to `after`.
pub(crate) fn field_changes(before: &Machine, after: &Machine) -> SettingsChanges {
    let as_map = |machine: &Machine| match serde_json::to_value(machine) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let (before, after) = (as_map(before), as_map(after));
    let mut changes: SettingsChanges = after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .collect();
    changes.extend(before.keys().filter(|key| !after.contains_key(*key)).map(|key| (key.clone(), None)));
    changes
}

/// For as long as it lives nobody else changes the settings it is on.
pub(crate) struct Lock(File);

impl Drop for Lock {
    /// A program that is just being started has a copy of every descriptor until it runs.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The lock on the settings' file at `path`. `None` if there is no file yet, or on a drive that has no locks,
/// where they are changed without one.
fn lock(path: &Path) -> Result<Option<Lock>> {
    let end = Instant::now() + LOCK_WAIT;
    let failed = |why: &dyn std::fmt::Display| {
        Failure(format!("{} can't be locked, so nothing was changed: {why}.", path.display()))
    };
    loop {
        // To write too, as a drive of another PC may want for a lock that keeps others out.
        let opened = match File::options().read(true).write(true).open(path) {
            Err(why) if why.kind() == ErrorKind::PermissionDenied => File::open(path),
            opened => opened,
        };
        let file = match opened {
            Err(why) if why.kind() == ErrorKind::NotFound => return Ok(None),
            opened => opened.map_err(|why| failed(&why))?,
        };
        match file.try_lock() {
            Ok(()) => {
                let lock = Lock(file);
                let held = lock.0.metadata().map_err(|why| failed(&why))?;
                let is_it = |there: fs::Metadata| (there.dev(), there.ino()) == (held.dev(), held.ino());
                if fs::metadata(path).is_ok_and(is_it) {
                    return Ok(Some(lock));
                }
            }
            Err(TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(LOCK_POLL),
            Err(TryLockError::WouldBlock) => return Err(failed(&"another program holds it")),
            Err(TryLockError::Error(why)) if has_no_locks(&why) => return Ok(None),
            Err(TryLockError::Error(why)) => return Err(failed(&why)),
        }
    }
}

/// The lock on the settings of the machine `which` is of, for whoever takes all of it away.
pub(crate) fn lock_known(context: &Context, which: &WhichMachine) -> Result<Option<Lock>> {
    let lock = lock(&context.paths.machines.join(&which.id).join(MACHINE_FILE))?;
    which.check(context)?;
    Ok(lock)
}

/// Whether somebody holds the settings in this folder right now.
pub(crate) fn is_held(folder: &Path) -> bool {
    let file = File::open(folder.join(MACHINE_FILE));
    file.is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

impl Machine {
    /// Replaces the file in one step, so a crash can't leave half of it. Which controller the disk is
    /// on is kept as the file has it: only a start moves the disk, with [`Machine::save_disk_place`],
    /// and the app holds its own copy of each machine from when it opened, which a setting changed
    /// there saves.
    pub fn save(&self, context: &Context) -> Result<()> {
        self.save_locked(context, |saving| {
            if let Some(nvme) = self.saved_switch(context, "nvme") {
                saving.nvme = nvme;
            }
            if let Some(virtio_disk) = self.saved_switch(context, "virtio_disk") {
                saving.virtio_disk = virtio_disk;
            }
            // A Windows machine's network card is moved by a start too, as Windows has the driver.
            if self.kind == Kind::Windows
                && let Some(virtio_net) = self.saved_switch(context, "virtio_net")
            {
                saving.virtio_net = virtio_net;
            }
        })
    }

    /// Saves the machine with its disk on the controller this copy says, and a Windows machine's network
    /// card as this copy has it.
    pub fn save_disk_place(&self, context: &Context) -> Result<()> {
        self.save_locked(context, |_| ())
    }

    fn save_locked(&self, context: &Context, keep: impl FnOnce(&mut Machine)) -> Result<()> {
        let file = self.folder(context).join(MACHINE_FILE);
        let _lock = lock(&file)?;
        self.check_is_there(context)?;
        let mut saving = self.clone();
        keep(&mut saving);
        saving.check_to_save(context)?;
        write_json(&file, &saving)
    }

    /// The same, for a save that names other disks than before: once this returns, a power cut can't take
    /// it back, and before that it leaves the settings that name the old ones.
    pub(crate) fn save_disks(&self, context: &Context) -> Result<()> {
        let file = self.folder(context).join(MACHINE_FILE);
        let _lock = lock(&file)?;
        self.check_is_there(context)?;
        self.check_to_save(context)?;
        let text = serde_json::to_string_pretty(self).map_err(|error| Failure(error.to_string()))?;
        own_files::replace(context, self, &file, |new| Ok(fs::write(new, text + "\n")?))
    }

    /// Refuses a copy of a machine that was read and has gone since, or that another has the id of: a save would
    /// make a machine of its settings alone.
    fn check_is_there(&self, context: &Context) -> Result<()> {
        let which = self.which();
        which.check(context)?;
        if which.folder.is_some() && !which.is_there(context) {
            return Err(Failure(format!("{} has gone, so nothing was saved.", self.id)));
        }
        Ok(())
    }

    /// Whether the saved file has the switch `name` on, or nothing if there's no file to say.
    fn saved_switch(&self, context: &Context, name: &str) -> Option<bool> {
        let text = fs::read_to_string(self.folder(context).join(MACHINE_FILE)).ok()?;
        let saved: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(saved.get(name).and_then(serde_json::Value::as_bool).unwrap_or(false))
    }

    pub(crate) fn check_to_save(&self, context: &Context) -> Result<()> {
        let found = self.problems(crate::settings::max_vram_gib_for(context, self)).into_iter().next();
        found.map_or(Ok(()), |problem| Err(Failure(problem)))
    }

    /// `saved`, which is the machine as its file has it now, with what changed from `known` to this
    /// copy. `known` is the file as this copy was last read from it or saved to it, so a field this copy
    /// didn't change takes whatever the command line or a task has saved since.
    pub fn caught_up(&self, known: &Machine, saved: &Machine) -> Result<Machine> {
        saved.with_changes(&field_changes(known, self))
    }

    /// Saves only what changed from `known` to this copy, onto the machine as its file has it now, and
    /// returns the machine as it was saved. See [`Machine::caught_up`].
    pub fn save_changes(&self, context: &Context, known: &Machine) -> Result<Machine> {
        let saved = load(context, &self.id)?;
        let changed = self.caught_up(known, &saved)?;
        changed.save(context)?;
        if changed.cpu_placement != saved.cpu_placement {
            crate::cpu_placement::start(context, &changed);
        }
        load(context, &self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use std::thread;

    fn lab(context: &Context) -> Machine {
        let machine = Machine { kind: Kind::Plain, cores: 1, ..Machine::new("lab", "Lab", "/d", "/v") };
        machine.save(context).unwrap();
        load(context, "lab").unwrap()
    }

    #[test]
    fn a_save_waits_for_whoever_holds_the_settings() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let lab = lab(&context);
        let held = lock_known(&context, &lab.which()).unwrap();
        assert!(is_held(&lab.folder(&context)));
        let renamed = Machine { name: "Renamed".into(), ..lab.clone() };
        thread::scope(|scope| {
            let later = scope.spawn(|| renamed.save(&context));
            thread::sleep(Duration::from_millis(100));
            assert!(!later.is_finished(), "it wrote while another held the settings");
            assert_eq!(load(&context, "lab").unwrap().name, "Lab");
            drop(held);
            later.join().unwrap().unwrap();
        });
        assert_eq!(load(&context, "lab").unwrap().name, "Renamed");
        assert!(!is_held(&lab.folder(&context)));
    }

    #[test]
    fn a_copy_of_a_machine_that_has_gone_makes_no_machine_of_its_settings() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let known = lab(&context);
        fs::rename(known.folder(&context), scratch.path("gone")).unwrap();
        assert!(known.save(&context).unwrap_err().0.contains("has gone"));
        assert!(!known.folder(&context).exists());
        lab(&context);
        assert!(known.save(&context).unwrap_err().0.contains("another machine"));
        assert!(lock_known(&context, &known.which()).is_err());
    }
}
