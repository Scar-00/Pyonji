//! What a server takes from the config of the machine it runs on.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use mlua::{HookTriggers, Lua, Table, VmState};

/// How long a config may take before it is given up on.
const TIME_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// The name or path of the shell sessions run.
    pub shell: Option<String>,
    /// Where they start.
    pub default_cwd: Option<String>,
    /// Where to accept apps from other machines, if at all.
    pub listen: Option<String>,
}

/// The config file, read again once it has changed.
pub struct Config {
    path: Option<PathBuf>,
    last: Mutex<Option<(SystemTime, Settings)>>,
}

impl Config {
    /// The one at `path`, or where an installed app keeps it.
    pub fn new(path: Option<PathBuf>) -> Arc<Self> {
        let installed = || Some(dirs::config_local_dir()?.join("pyonji").join("init.lua"));
        Arc::new(Self {
            path: path.or_else(installed),
            last: Mutex::default(),
        })
    }

    /// The settings as the config has them now.
    pub async fn settings(self: &Arc<Self>) -> Settings {
        let config = self.clone();
        // There is no telling what a config does.
        tokio::task::spawn_blocking(move || config.load())
            .await
            .unwrap_or_default()
    }

    fn load(&self) -> Settings {
        let Some(path) = &self.path else {
            return Settings::default();
        };
        // There need not be one.
        let Ok(changed) = path.metadata().and_then(|file| file.modified()) else {
            return Settings::default();
        };
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((read, settings)) = &*last
            && *read == changed
        {
            return settings.clone();
        }
        let settings = read(path).unwrap_or_else(|error| {
            eprintln!("can't read the config: {error}");
            Settings::default()
        });
        *last = Some((changed, settings.clone()));
        settings
    }
}

fn read(path: &Path) -> mlua::Result<Settings> {
    let lua = Lua::new();
    let started = Instant::now();
    let often = HookTriggers::new().every_nth_instruction(100_000);
    lua.set_hook(often, move |_, _| {
        if started.elapsed() > TIME_LIMIT {
            return Err(mlua::Error::runtime("it takes too long"));
        }
        Ok(VmState::Continue)
    })?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let found: Table = lua
        .load(include_str!("settings.lua"))
        .set_name("=settings.lua")
        .call(dir.to_string_lossy())?;
    // The app tells about what is wrong with it. What came before still counts.
    if let Err(error) = lua.load(path).exec() {
        eprintln!("the config goes wrong: {error}");
    }
    let setting = |key| {
        found.get(key).unwrap_or_else(|error| {
            eprintln!("bad `{key}` in the config: {error}");
            None
        })
    };
    Ok(Settings {
        shell: setting("shell"),
        default_cwd: setting("default_cwd"),
        listen: setting("server_listen"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(config: &str) -> Settings {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, config).unwrap();
        read(&path).unwrap()
    }

    #[test]
    fn configs_written_for_the_app_can_be_read() {
        // The one a new user gets, and what is likely to be in others.
        assert_eq!(
            settings(include_str!("../../../resources/default.lua")),
            Settings::default()
        );
        let found = settings(
            r#"
            local themes = require("lua.themes")
            local tabs = 0
            for _, tab in pairs(py.sessions) do tabs = tabs + #tab end
            for _ in ipairs(py.detached_sessions) do tabs = tabs + 1 end
            py:bind(Keybind({ "ctrl" }, "A"), py.switch_tab(py.current_tab + 1))
            py:register("theme", function(name) py:config({ colors = themes[name] }) end)
            if py.tab_count > 1 then py:close(py.active_session) end
            print("font " .. py.font_size)
            py:config({ colors = themes.nord, shell = "sh", default_cwd = "~/dev" })
            py:config({ server_listen = function() return "0.0.0.0" end, font_size = 12 })
            "#,
        );
        assert_eq!(
            found,
            Settings {
                shell: Some("sh".into()),
                default_cwd: Some("~/dev".into()),
                listen: Some("0.0.0.0".into()),
            }
        );
    }

    #[test]
    fn a_broken_config_counts_as_far_as_it_goes() {
        let found = settings("py:config({ shell = 'sh', default_cwd = {} }) error('no')");
        assert_eq!(found.shell.as_deref(), Some("sh"));
        assert_eq!(found.default_cwd, None);
        assert_eq!(settings("this is not Lua"), Settings::default());
        // Rather than hold up the server for good.
        assert_eq!(settings("while true do end"), Settings::default());
    }

    #[tokio::test]
    async fn a_config_is_read_again_once_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        let config = Config::new(Some(path.clone()));
        assert_eq!(config.settings().await, Settings::default());
        for (shell, time) in [("sh", 1), ("bash", 2)] {
            std::fs::write(&path, format!("py:config({{ shell = '{shell}' }})")).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(time))
                .unwrap();
            assert_eq!(config.settings().await.shell.as_deref(), Some(shell));
        }
    }
}
