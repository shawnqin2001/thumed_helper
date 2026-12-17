use crate::config::{self, AppPaths};
use crate::error::{Invalid, Result};
use crate::runner::{CommandRunner, CommandSpec};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn validate_password(password: &str) -> Result<()> {
    if password.trim().is_empty() || password.chars().any(char::is_control) {
        return Err(Invalid::SavedCredentials.into());
    }
    Ok(())
}

/// Lecture account and active kubeconfig context metadata.
///
/// Only the lecture TUI deliberately displays the account/password. Never
/// derive `Debug` or include kubeconfig private keys/tokens in a report.
pub struct UserInfo {
    pub user: String,
    pub password: String,
    pub context: String,
    pub server: String,
    pub namespace: String,
    pub customized: bool,
    config_user: String,
}

impl UserInfo {
    pub fn load(paths: &AppPaths, runner: &dyn CommandRunner) -> Result<Self> {
        Self::load_with_startup_password(paths, runner, None)
    }

    pub fn load_with_startup_password(
        paths: &AppPaths,
        runner: &dyn CommandRunner,
        password: Option<&str>,
    ) -> Result<Self> {
        Self::from_kubeconfig(paths, runner)?.apply_startup_password(paths, password)
    }

    pub fn from_kubeconfig(paths: &AppPaths, runner: &dyn CommandRunner) -> Result<Self> {
        // Flatten validates referenced cert/key files. Only safe metadata is
        // selected: no --raw output, private key material or authentication token.
        let spec = CommandSpec::new(paths.resolve_tool("kubectl")).args([
            "config",
            "view",
            "--minify",
            "--flatten",
            "-o",
            concat!(
                "jsonpath={.current-context}{\"\\n\"}{.contexts[0].context.user}",
                "{\"\\n\"}{.clusters[0].cluster.server}{\"\\n\"}{.contexts[0].context.namespace}"
            ),
        ]);
        let output = runner.run_command(&spec)?;
        Self::from_config_view(&output)
    }

    pub fn from_config_view(output: &str) -> Result<Self> {
        // The jsonpath template emits literal LF (`\n`) delimiters on every OS,
        // so any `\r` or other control character in a field is rejected verbatim.
        let fields: Vec<&str> = output.split('\n').collect();
        if fields.len() != 4
            || fields[0].trim().is_empty()
            || fields[2].trim().is_empty()
            || fields
                .iter()
                .any(|field| field.chars().any(char::is_control))
        {
            return Err(Invalid::KubeUser.into());
        }
        let mut info = Self::from_username(fields[1])?;
        // Preserve exact context and server strings so distinct identities
        // differing only by whitespace cannot share a credential scope.
        info.context = fields[0].to_string();
        info.server = fields[2].to_string();
        if !fields[3].trim().is_empty() {
            info.namespace = fields[3].trim().to_string();
        }
        Ok(info)
    }

    pub fn from_username(user: &str) -> Result<Self> {
        let user = user.trim();
        if user.is_empty()
            || matches!(user, "." | "..")
            || !user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-@".contains(c))
        {
            return Err(Invalid::KubeUser.into());
        }
        Ok(Self {
            user: user.to_string(),
            password: config::LECTURE_PASSWORD.to_string(),
            context: String::new(),
            server: String::new(),
            namespace: "default".to_string(),
            customized: false,
            config_user: user.to_string(),
        })
    }

    fn scope(&self) -> String {
        format!("{}\t{}\t{}", self.context, self.server, self.config_user)
    }

    fn validate_credentials(&self) -> Result<()> {
        Self::from_username(&self.user).map_err(|_| Invalid::SavedCredentials)?;
        validate_password(&self.password)
    }

    fn apply_startup_password(self, paths: &AppPaths, password: Option<&str>) -> Result<Self> {
        let Some(password) = password else {
            return self.load_override(paths);
        };
        // Preserve an existing scoped username override when only the startup
        // password is changed, repair corrupt matching overrides, and never
        // overwrite another context's file when accepting the default password.
        let (mut info, must_write_default) = match self.inspect_override(paths)? {
            OverrideState::Absent(base) => (base, false),
            OverrideState::Valid(loaded) => (loaded, true),
            OverrideState::CorruptMatching(base) => (base, true),
        };
        if !must_write_default && password == config::LECTURE_PASSWORD {
            return Ok(info);
        }
        info.password = password.to_string();
        info.validate_credentials()?;
        info.save(paths)?;
        info.customized = true;
        Ok(info)
    }

    fn inspect_override(self, paths: &AppPaths) -> Result<OverrideState> {
        let text = match std::fs::read_to_string(paths.credentials_file()) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(OverrideState::Absent(self));
            }
            Err(error) => return Err(error.into()),
        };
        let fields: Vec<_> = text.lines().collect();
        if fields.first().copied() != Some(self.scope().as_str()) {
            return Ok(OverrideState::Absent(self));
        }
        if fields.len() != 3 {
            return Ok(OverrideState::CorruptMatching(self));
        }
        let saved_user = fields[1].trim().to_string();
        let saved_password = fields[2].to_string();
        if Self::from_username(&saved_user).is_ok() && validate_password(&saved_password).is_ok() {
            let mut candidate = self;
            candidate.user = saved_user;
            candidate.password = saved_password;
            candidate.customized = true;
            Ok(OverrideState::Valid(candidate))
        } else {
            Ok(OverrideState::CorruptMatching(self))
        }
    }

    fn load_override(mut self, paths: &AppPaths) -> Result<Self> {
        let text = match std::fs::read_to_string(paths.credentials_file()) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(self),
            Err(error) => return Err(error.into()),
        };
        let fields: Vec<_> = text.lines().collect();
        // A saved account must never leak into a different context/cluster/user.
        if fields.first().copied() != Some(self.scope().as_str()) {
            return Ok(self);
        }
        if fields.len() != 3 {
            return Err(Invalid::SavedCredentials.into());
        }
        self.user = fields[1].trim().to_string();
        self.password = fields[2].to_string();
        self.validate_credentials()?;
        self.customized = true;
        Ok(self)
    }

    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        self.validate_credentials()?;
        if self.context.is_empty() || self.server.is_empty() {
            return Err(Invalid::KubeUser.into());
        }
        let dir = paths.config_dir();
        std::fs::create_dir_all(dir)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary = dir.join(format!(
            ".lecture-user-{}-{}.tmp",
            std::process::id(),
            nonce
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        let result = (|| -> Result<()> {
            writeln!(
                file,
                "{}\n{}\n{}",
                self.scope(),
                self.user.trim(),
                self.password
            )?;
            file.sync_all()?;
            drop(file);
            // Replace only after writing succeeds, retaining the old file on error.
            std::fs::rename(&temporary, paths.credentials_file())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
}

enum OverrideState {
    Absent(UserInfo),
    Valid(UserInfo),
    CorruptMatching(UserInfo),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ThumedError;

    fn unique_paths(name: &str) -> AppPaths {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thumed_credentials_test_{}_{}", name, nanos));
        AppPaths::new(dir.clone(), dir.join("kubeconfig"))
    }

    #[test]
    fn lecture_credentials_use_config_username_and_default_password() {
        let info = UserInfo::from_username("student01\n").unwrap();
        assert_eq!(info.user, "student01");
        assert_eq!(info.password, config::LECTURE_PASSWORD);
        for invalid in ["", " \n", "../user", "student\nother", ".."] {
            assert!(matches!(
                UserInfo::from_username(invalid),
                Err(ThumedError::Invalid(Invalid::KubeUser))
            ));
        }
    }

    #[test]
    fn from_config_view_rejects_control_chars_and_preserves_scope_whitespace() {
        let empty_ns = "lesson\nstudent01\nhttps://fixture.invalid\n";
        let info = UserInfo::from_config_view(empty_ns).unwrap();
        assert_eq!(info.context, "lesson");
        assert_eq!(info.user, "student01");
        assert_eq!(info.server, "https://fixture.invalid");
        assert_eq!(info.namespace, "default");

        for with_cr in [
            "lesson\r\nstudent01\nhttps://fixture.invalid\nclass",
            "lesson\nstud\rent01\nhttps://fixture.invalid\nclass",
            "lesson\nstudent01\nhttps://fixture.invalid\nclass\r",
        ] {
            assert!(matches!(
                UserInfo::from_config_view(with_cr),
                Err(ThumedError::Invalid(Invalid::KubeUser))
            ));
        }

        let trimmed_a =
            UserInfo::from_config_view("lesson\nstudent01\nhttps://fixture.invalid\n").unwrap();
        let trimmed_b =
            UserInfo::from_config_view("lesson \nstudent01\nhttps://fixture.invalid\n").unwrap();
        assert_ne!(trimmed_a.scope(), trimmed_b.scope());
    }

    #[test]
    fn saved_credentials_round_trip_and_are_scoped_to_context() {
        let paths = unique_paths("roundtrip");
        let snapshot = "lesson\nstudent01\nhttps://fixture.invalid\nclass";
        let mut info = UserInfo::from_config_view(snapshot).unwrap();
        info.user = "edited".into();
        info.password = " secret value ".into();
        info.save(&paths).unwrap();

        let loaded = UserInfo::from_config_view(snapshot)
            .unwrap()
            .load_override(&paths)
            .unwrap();
        assert_eq!(loaded.user, "edited");
        assert_eq!(loaded.password, " secret value ");
        assert!(loaded.customized);

        let different = UserInfo::from_config_view("other\nstudent02\nhttps://fixture.invalid\n")
            .unwrap()
            .load_override(&paths)
            .unwrap();
        assert_eq!(different.user, "student02");
        assert_eq!(different.password, config::LECTURE_PASSWORD);

        info.password = "updated".into();
        info.save(&paths).unwrap();
        assert_eq!(
            UserInfo::from_config_view(snapshot)
                .unwrap()
                .load_override(&paths)
                .unwrap()
                .password,
            "updated"
        );

        let before = std::fs::read(paths.credentials_file()).unwrap();
        info.password = "bad\nvalue".into();
        assert!(info.save(&paths).is_err());
        assert_eq!(std::fs::read(paths.credentials_file()).unwrap(), before);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(paths.credentials_file())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(std::fs::read_dir(paths.config_dir()).unwrap().count(), 1);
        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn startup_default_password_does_not_create_override_or_clobber_saved() {
        let paths = unique_paths("startup_pw");
        let snapshot = "lesson\nstudent01\nhttps://fixture.invalid\nclass";

        let fresh = UserInfo::from_config_view(snapshot)
            .unwrap()
            .apply_startup_password(&paths, Some(config::LECTURE_PASSWORD))
            .unwrap();
        assert!(!fresh.customized);
        assert_eq!(fresh.password, config::LECTURE_PASSWORD);
        assert!(!paths.credentials_file().exists());

        let custom = UserInfo::from_config_view(snapshot)
            .unwrap()
            .apply_startup_password(&paths, Some("MySecret1"))
            .unwrap();
        assert!(custom.customized);
        assert_eq!(custom.password, "MySecret1");
        assert!(paths.credentials_file().is_file());

        // Re-running with None preserves the saved custom password.
        let preserved = UserInfo::from_config_view(snapshot)
            .unwrap()
            .apply_startup_password(&paths, None)
            .unwrap();
        assert!(preserved.customized);
        assert_eq!(preserved.password, "MySecret1");

        // Editing only the startup password preserves a customized username in the same scope.
        let mut renamed = custom;
        renamed.user = "custom_user".into();
        renamed.save(&paths).unwrap();
        let updated_pw = UserInfo::from_config_view(snapshot)
            .unwrap()
            .apply_startup_password(&paths, Some("NewPass2"))
            .unwrap();
        assert_eq!(updated_pw.user, "custom_user");
        assert_eq!(updated_pw.password, "NewPass2");

        // Accepting the default password in a DIFFERENT context must not clobber
        // the saved override for `lesson`.
        let before = std::fs::read(paths.credentials_file()).unwrap();
        let other = UserInfo::from_config_view("other\nstudent02\nhttps://fixture.invalid\n")
            .unwrap()
            .apply_startup_password(&paths, Some(config::LECTURE_PASSWORD))
            .unwrap();
        assert!(!other.customized);
        assert_eq!(std::fs::read(paths.credentials_file()).unwrap(), before);

        // A corrupt override matching the active scope is repaired even when
        // the user submits the default password.
        let base = UserInfo::from_config_view(snapshot).unwrap();
        std::fs::write(
            paths.credentials_file(),
            format!("{}\nbroken\n", base.scope()),
        )
        .unwrap();
        let repaired = UserInfo::from_config_view(snapshot)
            .unwrap()
            .apply_startup_password(&paths, Some(config::LECTURE_PASSWORD))
            .unwrap();
        assert_eq!(repaired.password, config::LECTURE_PASSWORD);
        let reloaded = UserInfo::from_config_view(snapshot)
            .unwrap()
            .load_override(&paths)
            .unwrap();
        assert_eq!(reloaded.password, config::LECTURE_PASSWORD);

        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn validate_password_rejects_blank_and_control_characters() {
        assert!(validate_password("Test1234").is_ok());
        assert!(validate_password(" spaced pass ").is_ok());
        for bad in ["", "   ", "bad\npass", "bad\tpass"] {
            assert!(matches!(
                validate_password(bad),
                Err(ThumedError::Invalid(Invalid::SavedCredentials))
            ));
        }
    }
}
