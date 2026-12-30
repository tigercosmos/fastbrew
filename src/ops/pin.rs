//! `pin`/`unpin`: a `var/homebrew/pinned/<name>` symlink to the pinned keg.
//!
//! Port of `FormulaPin` (`formula_pin.rb`). `cli::mutate` prints the messages
//! of `cmd/pin.rb` and `cmd/unpin.rb`.

use crate::config::Config;
use crate::error::Result;
use crate::keg::{self, Keg, installed};
use crate::model::FormulaEntry;

/// Pin the newest installed keg, under the name of the rack that holds it. An
/// existing pin stays as it is, even when a newer keg has been installed.
pub fn pin(cfg: &Config, formula: &FormulaEntry) -> Result<()> {
    if installed::is_pinned(cfg, formula) {
        return Ok(());
    }
    let Some(latest) = installed::installed_kegs(cfg, formula)
        .into_iter()
        .max_by(Keg::cmp_scheme_and_version)
    else {
        return Ok(());
    };
    std::fs::create_dir_all(cfg.pinned_kegs())?;
    keg::make_relative_symlink(&cfg.pinned_record(&latest.name), &latest.path)?;
    Ok(())
}

/// Drop the pin, under whichever of the formula's names it was recorded.
pub fn unpin(cfg: &Config, formula: &FormulaEntry) -> Result<()> {
    let record = installed::pin_record(cfg, formula);
    if record.is_symlink() {
        std::fs::remove_file(&record)?;
    }
    // `Utils::Path.rmdir_if_possible(HOMEBREW_PINNED_KEGS)`.
    let _ = std::fs::remove_dir(cfg.pinned_kegs());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sandbox(kegs: &[&str]) -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        for keg in kegs {
            std::fs::create_dir_all(cfg.cellar.join(keg)).unwrap();
        }
        (tmp, cfg)
    }

    fn formula(name: &str, oldnames: &[&str]) -> FormulaEntry {
        FormulaEntry {
            name: name.into(),
            oldnames: oldnames.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn pins_the_latest_keg_with_a_relative_symlink() {
        let (_tmp, cfg) = sandbox(&["jq/1.8.2", "jq/1.8.10"]);
        let jq = formula("jq", &[]);
        pin(&cfg, &jq).unwrap();
        let record = cfg.pinned_record("jq");
        let target = || std::fs::read_link(&record).unwrap();
        assert_eq!(target(), PathBuf::from("../../../Cellar/jq/1.8.10"));

        // A second `pin` does not move it to a newer keg.
        std::fs::create_dir_all(cfg.cellar.join("jq/1.9")).unwrap();
        pin(&cfg, &jq).unwrap();
        assert_eq!(target(), PathBuf::from("../../../Cellar/jq/1.8.10"));

        unpin(&cfg, &jq).unwrap();
        assert!(!record.is_symlink());
        assert!(!cfg.pinned_kegs().exists(), "the empty dir is pruned");
        unpin(&cfg, &jq).unwrap();
    }

    #[test]
    fn a_pin_may_be_under_an_old_name() {
        let (_tmp, cfg) = sandbox(&["old/1.0"]);
        let new = formula("new", &["old"]);
        pin(&cfg, &new).unwrap();
        // The record is named after the rack, not after the formula.
        assert!(cfg.pinned_record("old").is_symlink());
        std::fs::create_dir_all(cfg.cellar.join("new/2.0")).unwrap();
        pin(&cfg, &new).unwrap();
        assert!(!cfg.pinned_record("new").is_symlink());
        assert_eq!(
            installed::pinned_version(&cfg, &new).unwrap().to_string(),
            "1.0"
        );
        unpin(&cfg, &new).unwrap();
        assert!(!installed::is_pinned(&cfg, &new));
    }

    #[test]
    fn nothing_is_pinned_without_a_keg() {
        let (_tmp, cfg) = sandbox(&[]);
        pin(&cfg, &formula("wget", &[])).unwrap();
        assert!(!cfg.pinned_kegs().exists());
    }
}
