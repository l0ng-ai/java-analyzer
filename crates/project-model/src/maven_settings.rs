//! Maven 的 `settings.xml`：本地仓库位置、镜像和 `<activeProfiles>`；以及运行 `mvn` 的方式。
//!
//! 和 Maven 一样有两级配置：用户级 `~/.m2/settings.xml`（或显式指定的设置文件，相当于
//! `mvn -s`）优先，其次是安装目录下的 `conf/settings.xml`（显式指定的安装、`MAVEN_HOME` /
//! `M2_HOME`，或者 `PATH` 上 `mvn` 所在的安装）。

use std::{
    cell::Cell,
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, RwLock,
    },
    time::Duration,
};

use serde::Deserialize;

use crate::{
    maven_output::{launcher_error, reported_error, LINE_LIMIT},
    xml::{self, XmlNode},
};

/// 显式指定的 Maven 设置：编辑器配置里的 `maven.home` / `maven.settings` 等，
/// 或者 `java-analyzer.toml` 的 `[maven]` 节。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MavenSetup {
    /// Maven 的安装目录：运行其中的 `bin/mvn`，优先于 Maven Wrapper 和 `PATH`
    pub home: Option<PathBuf>,
    /// 代替 `~/.m2/settings.xml` 的用户级 `settings.xml`（相当于 `mvn -s`）
    pub settings: Option<PathBuf>,
    /// 本地仓库的目录（相当于 `-Dmaven.repo.local`），优先于一切自动发现
    pub local_repository: Option<PathBuf>,
    /// 激活（`id`）和停用（`!id`）的 profile（相当于 `mvn -P`），排在 `.mvn/maven.config` 的后面
    pub profiles: Vec<String>,
}

impl MavenSetup {
    /// 自己没写的项用 `fallback` 的。
    fn or(&self, fallback: &MavenSetup) -> MavenSetup {
        MavenSetup {
            home: self.home.clone().or_else(|| fallback.home.clone()),
            settings: self.settings.clone().or_else(|| fallback.settings.clone()),
            local_repository: self
                .local_repository
                .clone()
                .or_else(|| fallback.local_repository.clone()),
            profiles: if self.profiles.is_empty() {
                fallback.profiles.clone()
            } else {
                self.profiles.clone()
            },
        }
    }
}

/// 编辑器配置里的设置。
static CLIENT_SETUP: RwLock<MavenSetup> = RwLock::new(MavenSetup {
    home: None,
    settings: None,
    local_repository: None,
    profiles: Vec::new(),
});
/// 工作区里 `java-analyzer.toml` 的 `[maven]`，优先于编辑器配置。
static PROJECT_SETUP: RwLock<MavenSetup> = RwLock::new(MavenSetup {
    home: None,
    settings: None,
    local_repository: None,
    profiles: Vec::new(),
});

/// 设置编辑器配置里指定的 Maven 设置文件和本地仓库位置。
pub fn set_client_setup(setup: MavenSetup) {
    if let Ok(mut slot) = CLIENT_SETUP.write() {
        *slot = setup;
    }
}

/// 设置 `java-analyzer.toml` 里指定的 Maven 设置（路径已经是绝对的）。
pub(crate) fn set_project_setup(setup: MavenSetup) {
    if let Ok(mut slot) = PROJECT_SETUP.write() {
        *slot = setup;
    }
}

fn explicit_setup() -> MavenSetup {
    let project = PROJECT_SETUP.read().map(|s| s.clone()).unwrap_or_default();
    let client = CLIENT_SETUP.read().map(|s| s.clone()).unwrap_or_default();
    project.or(&client)
}

/// 自动发现时要看的环境：用户目录、Maven 安装目录、`MAVEN_OPTS`。
struct Environment {
    home: PathBuf,
    install: Option<PathBuf>,
    maven_opts: Option<String>,
}

impl Environment {
    fn current(explicit: &MavenSetup) -> Environment {
        let configured = ConfiguredMaven::find(explicit);
        Environment {
            home: dirs::home_dir().unwrap_or_default(),
            install: configured.map_or_else(maven_installation, |maven| Some(maven.install)),
            maven_opts: std::env::var("MAVEN_OPTS").ok(),
        }
    }

    /// 显式给出的路径里也可以用 `${user.home}`、`${env.NAME}`。
    fn expand(&self, path: &Path) -> PathBuf {
        PathBuf::from(interpolate(
            &path.to_string_lossy(),
            &self.home,
            self.install.as_deref(),
        ))
    }
}

/// [`MavenSetup::home`] 指定的安装。
#[derive(Debug, PartialEq, Eq)]
struct ConfiguredMaven {
    mvn: PathBuf,
    install: PathBuf,
}

impl ConfiguredMaven {
    /// 没有指定，或者目录里没有启动脚本时是 `None`：照没有指定的办法找。
    fn find(setup: &MavenSetup) -> Option<ConfiguredMaven> {
        // 编辑器里没填的设置可能以空字符串传过来
        let home = setup
            .home
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())?;
        let user_home = dirs::home_dir().unwrap_or_default();
        let home = PathBuf::from(interpolate(&home.to_string_lossy(), &user_home, None));
        let Some(mvn) = mvn_in(&home.join("bin"), LAUNCHERS) else {
            tracing::warn!("指定的 Maven 安装目录里没有 bin/mvn：{}", home.display());
            return None;
        };
        let install = installation_of(&mvn).unwrap_or(home);
        Some(ConfiguredMaven { mvn, install })
    }
}

/// 解析后的 Maven 设置：本地仓库和用户级 `settings.xml`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSetup {
    pub repo: PathBuf,
    /// 显式指定、而且存在的设置文件；要用 `-s` 传给 `mvn`
    pub settings: Option<PathBuf>,
    /// `-P` 激活和停用的 profile（见 [`MavenSetup::profiles`]）
    pub profiles: Vec<String>,
}

impl ResolvedSetup {
    /// 运行 `mvn` 时加的参数：用同一份设置、下载进同一个本地仓库，下载到的构件才能被读到。
    pub fn cli_args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        if let Some(settings) = &self.settings {
            args.push(OsString::from("-s"));
            args.push(settings.clone().into_os_string());
        }
        let mut repo = OsString::from("-Dmaven.repo.local=");
        repo.push(&self.repo);
        args.push(repo);
        args
    }

    /// 在工程自己的 POM 上运行 `mvn` 时再加的 `-P`；下载构件用的临时 POM 里没有这些 profile。
    pub fn profile_args(&self) -> Vec<OsString> {
        if self.profiles.is_empty() {
            return Vec::new();
        }
        vec![OsString::from("-P"), self.profiles.join(",").into()]
    }

    /// 区分不同设置的键：`mvn` 下载失败的记录按它分开。
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}",
            explicit_setup()
                .home
                .map(|home| home.display().to_string())
                .unwrap_or_default(),
            self.repo.display(),
            self.settings
                .as_deref()
                .map(|s| s.display().to_string())
                .unwrap_or_default()
        )
    }
}

/// 当前生效的 Maven 设置（见 [`local_repository`]）。
pub(crate) fn resolved_setup() -> ResolvedSetup {
    let explicit = explicit_setup();
    resolve(&explicit, &Environment::current(&explicit))
}

/// Maven 本地仓库的位置。依次看：显式指定的本地仓库（`java-analyzer.toml`，其次编辑器配置）、
/// `MAVEN_OPTS` 里的 `-Dmaven.repo.local`、用户级 `settings.xml`（显式指定的设置文件，
/// 没有时是 `~/.m2/settings.xml`）的 `localRepository`、安装目录 `conf/settings.xml` 的
/// `localRepository`，都没有时是 `~/.m2/repository`。
pub fn local_repository() -> PathBuf {
    resolved_setup().repo
}

fn resolve(explicit: &MavenSetup, env: &Environment) -> ResolvedSetup {
    let settings = explicit.settings.as_deref().map(|s| env.expand(s));
    let settings = match settings {
        Some(path) if path.is_file() => Some(path),
        Some(path) => {
            tracing::warn!("指定的 Maven 设置文件不存在：{}", path.display());
            None
        }
        None => None,
    };
    let repo = match &explicit.local_repository {
        Some(repo) => env.expand(repo),
        None => {
            let from_opts = env
                .maven_opts
                .as_deref()
                .and_then(repo_local_from_opts)
                .map(|raw| interpolate(&raw, &env.home, env.install.as_deref()));
            from_opts
                .or_else(|| {
                    settings_files(&env.home, settings.as_deref(), env.install.as_deref())
                        .iter()
                        .find_map(|path| {
                            let raw = local_repository_in(&std::fs::read_to_string(path).ok()?)?;
                            let install = maven_home_of(path).or(env.install.clone());
                            Some(interpolate(&raw, &env.home, install.as_deref()))
                        })
                })
                .map(PathBuf::from)
                .unwrap_or_else(|| env.home.join(".m2/repository"))
        }
    };
    ResolvedSetup {
        repo,
        settings,
        profiles: explicit.profiles.clone(),
    }
}

/// 所有存在的 `settings.xml`，用户级在前。
pub(crate) fn existing_settings_files() -> Vec<PathBuf> {
    let explicit = explicit_setup();
    let env = Environment::current(&explicit);
    let settings = resolve(&explicit, &env).settings;
    settings_files(&env.home, settings.as_deref(), env.install.as_deref())
}

#[cfg(test)]
thread_local! {
    /// 单元测试里 [`settings_profiles`] 看的用户目录和 Maven 安装目录：不读开发者自己的设置
    pub(crate) static PROFILE_DIRS: std::cell::RefCell<(PathBuf, Option<PathBuf>)> =
        const { std::cell::RefCell::new((PathBuf::new(), None)) };
}

/// What the settings files say about profiles.
#[derive(Debug, Default)]
pub(crate) struct SettingsProfiles {
    /// The `<activeProfiles>` ids and the file that lists each one, those of the user file first
    pub active: Vec<(String, PathBuf)>,
    /// The `<profile>` elements, those of the user file first. An id that the user file defines
    /// hides the profiles with that id in the installation's file
    pub defined: Vec<SettingsProfile>,
}

/// A `<profile>` of a settings file.
#[derive(Debug)]
pub(crate) struct SettingsProfile {
    pub id: String,
    pub activation: Option<XmlNode>,
    pub properties: Vec<(String, String)>,
}

/// `root` 处的工程在 `<activeProfiles>` 里激活的 profile id 和设置文件自己定义的 profile。和 Maven 一样，
/// 两份设置取并集；id 按原文，没有 `-P` 的逗号和 `!` 写法。
///
/// 和 `-P` 一样跟着工程走：只看这个根自己的 `java-analyzer.toml`，不用整个工作区共用的那份。
/// 说不准 Maven 实际读哪份设置、或者有一份读不全时一个都不激活：只激活一部分会选错依赖。`Err` 是原因。
/// `args` 和 `mvn_dir` 是工程的 `.mvn/maven.config` 的参数和放 `.mvn` 的目录。
pub(crate) fn settings_profiles(
    root: &Path,
    args: &[String],
    mvn_dir: Option<&Path>,
) -> Result<SettingsProfiles, String> {
    // 换掉了跑不起来的也一样：中途变了的话要再运行一次 Maven
    let wrapper =
        |_: &Path, _: &Path| Err("Maven Wrapper 用自己下载的安装，不知道它的全局设置".to_owned());
    let used = used_settings(root, args, mvn_dir, wrapper)?;
    let mut profiles = SettingsProfiles::default();
    for file in used.files {
        let Some((ids, mut defined)) = profiles_in(&file) else {
            return Err(format!("{} 读不全", file.display()));
        };
        let expand = |text: &mut String| *text = interpolate(text, &used.home, Some(&used.install));
        for profile in &mut defined {
            profile
                .activation
                .iter_mut()
                .for_each(|a| a.edit_text(&expand));
            profile.properties.iter_mut().for_each(|(_, v)| expand(v));
        }
        defined.retain(|own| profiles.defined.iter().all(|user| user.id != own.id));
        profiles
            .active
            .extend(ids.into_iter().map(|id| (id, file.clone())));
        profiles.defined.extend(defined);
    }
    Ok(profiles)
}

/// The settings files that Maven reads for the project at `root`, also with a wrapper. `None` when
/// that is not certain or an option may add a local repository.
pub(crate) fn settings_with_repositories(
    root: &Path,
    args: &[String],
    mvn_dir: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    let wrapper = |wrapper: &Path, home: &Path| {
        let works = wrapper_works(wrapper) != Some(false);
        let install = works.then(|| wrapper_installation(wrapper, home)).flatten();
        install.ok_or_else(|| "the wrapper has not downloaded its Maven".to_owned())
    };
    let used = used_settings(root, args, mvn_dir, wrapper).ok()?;
    let options = option_sources(mvn_dir, &used.home, environment);
    let adds_repository = options
        .iter()
        .flat_map(|text| text.split_whitespace())
        .any(|word| word.contains("repo") && !word.contains("-Dmaven.repo.local="));
    (!adds_repository).then_some(used.files)
}

/// An installation that `wrapper` has downloaded. Versions of the wrapper use different
/// directories: `None` when the global settings in these differ.
fn wrapper_installation(wrapper: &Path, home: &Path) -> Option<PathBuf> {
    let properties = wrapper
        .parent()?
        .join(".mvn/wrapper/maven-wrapper.properties");
    let properties = std::fs::read_to_string(properties).ok()?;
    let url = |line: &'_ str| Some(line.trim().strip_prefix("distributionUrl=")?.to_owned());
    let url = properties.lines().find_map(url)?;
    let archive = url.rsplit('/').next()?.strip_suffix(".zip")?;
    let name = archive.strip_suffix("-bin").unwrap_or(archive);
    let user_home = Some(environment("MAVEN_USER_HOME")).filter(|dir| !dir.is_empty());
    let user_home = user_home.map_or_else(|| home.join(".m2"), PathBuf::from);
    let dists = user_home.join("wrapper/dists");
    let folders = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    // `<name>/<hash>` of the script, `<name>-bin/<hash>/<name>` of the jar
    let hashes = [name.to_owned(), format!("{name}-bin")]
        .into_iter()
        .flat_map(|name| folders(dists.join(name)))
        .map(|hash| hash.path());
    let mut found = hashes
        .flat_map(|hash| [hash.join(name), hash])
        .filter_map(|dir| Some((std::fs::read(dir.join("conf/settings.xml")).ok()?, dir)));
    let (settings, install) = found.next()?;
    found.all(|(other, _)| other == settings).then_some(install)
}

/// 单元测试不看开发者自己的环境变量
fn environment(name: &str) -> String {
    if cfg!(test) {
        String::new()
    } else {
        std::env::var(name).unwrap_or_default()
    }
}

struct UsedSettings {
    home: PathBuf,
    install: PathBuf,
    files: Vec<PathBuf>,
}

/// 说不准 Maven 实际读哪份设置时是 `Err`。`of_wrapper` 给出 Maven Wrapper 用的安装。
fn used_settings(
    root: &Path,
    args: &[String],
    mvn_dir: Option<&Path>,
    of_wrapper: impl Fn(&Path, &Path) -> Result<PathBuf, String>,
) -> Result<UsedSettings, String> {
    let client = CLIENT_SETUP.read().map(|s| s.clone()).unwrap_or_default();
    let setup = crate::configured_maven_setup(root)
        .unwrap_or_default()
        .or(&client);
    let configured = ConfiguredMaven::find(&setup);
    #[cfg(not(test))]
    let env = Environment::current(&setup);
    #[cfg(test)]
    let env = PROFILE_DIRS.with(|dirs| {
        let (home, install) = dirs.borrow().clone();
        Environment {
            home,
            install,
            maven_opts: None,
        }
    });
    let install = if let Some(maven) = configured {
        maven.install
    } else if let Some(wrapper) = wrappers(root).next() {
        of_wrapper(&wrapper, &env.home)?
    } else {
        let mvn = mvn_on_path().into_iter().next().filter(|_| !cfg!(test));
        let Some(install) = running_installation(mvn.as_deref(), env.install.clone()) else {
            return Err("找不到 mvn 所在的安装目录，不知道它的全局设置".to_owned());
        };
        if is_other_installation(&environment("M2_HOME"), &install) {
            return Err("M2_HOME 指向另一个安装".to_owned());
        }
        install
    };
    // Maven 4 的设置文件位置由多层属性文件决定，还有项目级的设置
    if is_maven4(&install) {
        return Err("Maven 4 可能读别的设置文件".to_owned());
    }
    if settings_redirected(args, mvn_dir, &env.home, environment) {
        return Err("Maven 选项可能换掉设置文件或停用 profile".to_owned());
    }
    let user = setup
        .settings
        .map(|path| env.expand(&path))
        .filter(|path| path.is_file());
    Ok(UsedSettings {
        files: settings_files(&env.home, user.as_deref(), Some(&install)),
        home: env.home,
        install,
    })
}

/// 设置文件里的 `<activeProfile>` 和 `<profile>`；`<activeProfile>` 有读不准的（带前缀的元素、`${...}`、
/// 可能解错码的非 ASCII 字符）时是 `None`。
fn profiles_in(file: &Path) -> Option<(Vec<String>, Vec<SettingsProfile>)> {
    let text = xml::read(file).filter(|text| !text.contains(":activeProfile"))?;
    let root = xml::parse(&text)?;
    let ids: Vec<String> = root
        .children_named("activeProfiles")
        .flat_map(|list| list.children_named("activeProfile"))
        .map(|id| id.text.clone())
        .filter(|id| !id.is_empty())
        .collect();
    ids.iter()
        .all(|id| id.is_ascii() && !id.contains("${"))
        .then_some(())?;
    let defined = root
        .children_named("profiles")
        .flat_map(|list| list.children_named("profile"))
        .map(|profile| SettingsProfile {
            id: profile.child_text("id").unwrap_or("default").to_owned(),
            activation: profile.child("activation").cloned(),
            properties: profile
                .children_named("properties")
                .flat_map(|properties| &properties.children)
                .map(|property| (property.name.clone(), property.text.clone()))
                .collect(),
        })
        .collect();
    Some((ids, defined))
}

/// 实际运行的 Maven 的安装目录：`PATH` 上第一个 `mvn` 的，它不看 `MAVEN_HOME`；没有 `mvn` 时是 `fallback`。
/// 由 mise、asdf 的 shim 推不出安装目录，不能用别的安装代替。
fn running_installation(mvn: Option<&Path>, fallback: Option<PathBuf>) -> Option<PathBuf> {
    mvn.map_or(fallback, installation_of)
}

/// 安装目录里是不是 Maven 4（含预览版）。
fn is_maven4(install: &Path) -> bool {
    std::fs::read_dir(install.join("lib"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("maven-core-4")
        })
}

/// Maven 3.5 之前的启动脚本优先用 `M2_HOME`：它指向的是不是 `install` 之外的安装。
fn is_other_installation(m2_home: &str, install: &Path) -> bool {
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    !m2_home.is_empty() && real(install) != real(Path::new(m2_home))
}

/// `MAVEN_ARGS`，然后是可能有 JVM 选项的变量和文件。
fn option_sources(
    mvn_dir: Option<&Path>,
    home: &Path,
    var: impl Fn(&str) -> String,
) -> [String; 12] {
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    [
        var("MAVEN_ARGS"),
        var("MAVEN_OPTS"),
        var("MAVEN_DEBUG_OPTS"),
        var("JDK_JAVA_OPTIONS"),
        var("JAVA_TOOL_OPTIONS"),
        var("_JAVA_OPTIONS"),
        mvn_dir.map_or_else(String::new, |dir| read(dir.join(".mvn/jvm.config"))),
        // `mvn` 启动脚本先读这些文件，里面可以设上面的变量
        read(home.join(".mavenrc")),
        read(home.join("mavenrc_pre.bat")),
        read(home.join("mavenrc_pre.cmd")),
        read(PathBuf::from("/etc/mavenrc")),
        read(PathBuf::from("/usr/local/etc/mavenrc")),
    ]
}

/// Maven 的命令行或 JVM 选项是否可能让它读别的设置文件，或者停用里面的 profile。`var` 读环境变量。
fn settings_redirected(
    args: &[String],
    mvn_dir: Option<&Path>,
    home: &Path,
    var: impl Fn(&str) -> String,
) -> bool {
    let [maven_args, jvm @ ..] = option_sources(mvn_dir, home, var);
    let mut options = args
        .iter()
        .map(String::as_str)
        .chain(maven_args.split_whitespace());
    // `MAVEN_ARGS` 里的 `-P` 不读，里面可能有 `!id`
    let deactivates = maven_args
        .split_whitespace()
        .any(|arg| arg.starts_with("-P") || arg.starts_with("--activate-profiles"));
    // `-P=` 和 `-activate-profiles` 是 [`crate::maven`] 不认识的写法，里面可能有 `!id`
    deactivates
        || options.any(|arg| {
            [
                "-s",
                "-gs",
                "--settings",
                "--global-settings",
                "-global-settings",
                "-P=",
                "-activate-profiles",
            ]
            .iter()
            .any(|option| arg.starts_with(option))
        })
        || jvm.iter().any(|text| {
            ["-Duser.home=", "-Dmaven.conf=", "MAVEN_ARGS"]
                .iter()
                .any(|option| text.contains(option))
        })
}

/// `user_settings` 是显式指定的设置文件，代替 `~/.m2/settings.xml`。
fn settings_files(
    home: &Path,
    user_settings: Option<&Path>,
    install: Option<&Path>,
) -> Vec<PathBuf> {
    let mut files = vec![user_settings
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".m2/settings.xml"))];
    if let Some(install) = install {
        let global = install.join("conf/settings.xml");
        if !files.contains(&global) {
            files.push(global);
        }
    }
    files.retain(|f| f.is_file());
    files
}

/// 设置文件在某个 Maven 安装的 `conf/` 下时，那个安装目录就是其中 `${maven.home}` 的值。
fn maven_home_of(settings: &Path) -> Option<PathBuf> {
    let conf = settings.parent()?;
    (conf.file_name()? == "conf")
        .then(|| conf.parent().map(Path::to_path_buf))
        .flatten()
}

const WRAPPER: &str = if cfg!(windows) { "mvnw.cmd" } else { "mvnw" };

/// 这次运行里试过的 Maven Wrapper 和它能不能用，见 [`without_broken_wrapper`]。
static TRIED_WRAPPERS: Mutex<Vec<(PathBuf, bool)>> = Mutex::new(Vec::new());

/// `dir` 或上层目录里的 Maven Wrapper，跳过跑不起来的。
pub(crate) fn maven_wrapper(dir: &Path) -> Option<PathBuf> {
    wrappers(dir).find(|p| wrapper_works(p) != Some(false))
}

fn wrappers(dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let paths = dir.ancestors().map(|d| d.join(WRAPPER));
    paths.filter(|p| p.is_file())
}

fn tried_wrappers() -> MutexGuard<'static, Vec<(PathBuf, bool)>> {
    TRIED_WRAPPERS.lock().unwrap_or_else(|e| e.into_inner())
}

fn wrapper_works(wrapper: &Path) -> Option<bool> {
    let tried = tried_wrappers();
    let mut results = tried.iter().filter(|(path, _)| path == wrapper);
    results.next().map(|(_, works)| *works)
}

/// Windows 上提交的 `mvnw` 常常没有执行权限，要交给 `sh`。
fn wrapper_command(wrapper: &Path) -> Command {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(wrapper).map(|meta| meta.permissions().mode());
        if mode.is_ok_and(|mode| mode & 0o111 == 0) {
            let mut command = Command::new("sh");
            command.arg(wrapper);
            return command;
        }
    }
    Command::new(wrapper)
}

/// `command` 用 Maven Wrapper 运行失败之后：Wrapper 自己跑不起来（下载不到 Maven、换行符是 CRLF），
/// 而别的 Maven 可以时，同样的命令改用那个 Maven，这次运行里也不再用这个 Wrapper。Maven 自己的失败、
/// 两个都跑不起来的（`JAVA_HOME` 不对）不算。
fn without_broken_wrapper(command: &Command) -> Option<Command> {
    let dir = command.get_current_dir()?;
    let through_shell = command.get_program() == "sh";
    let wrapper = if through_shell {
        command.get_args().next()?
    } else {
        command.get_program()
    };
    let wrapper = Path::new(wrapper);
    if wrapper.file_name()? != WRAPPER {
        return None;
    }
    let above = wrapper.parent()?.parent()?;
    let runs = |mut maven: Command| {
        maven
            .arg("-v")
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        output_of(&mut maven).is_ok_and(|output| output.status.success())
    };
    // 几个工程同时运行同一个 Wrapper 时，别的线程可能已经试过。取消了的话两个都算跑不起来，不会记下
    let works = wrapper_works(wrapper).or_else(|| {
        let works = runs(wrapper_command(wrapper));
        if !works && !runs(launcher(None, above)) {
            return None;
        }
        if !works {
            tracing::warn!("{} 跑不起来，改用别的 Maven", wrapper.display());
        }
        tried_wrappers().push((wrapper.to_path_buf(), works));
        Some(works)
    });
    if works != Some(false) {
        return None;
    }
    let mut other = launcher(None, above);
    other
        .current_dir(dir)
        .args(command.get_args().skip(usize::from(through_shell)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => other.env(name, value),
            None => other.env_remove(name),
        };
    }
    Some(other)
}

/// 在 `dir` 里运行 Maven，带上 [`ResolvedSetup::cli_args`]。依次用：显式指定的安装、上层目录里的
/// Maven Wrapper、`PATH` 上的 `mvn`。
pub(crate) fn maven_command(dir: &Path, setup: &ResolvedSetup) -> Command {
    let mut command = launcher(ConfiguredMaven::find(&explicit_setup()), dir);
    // 语言服务器的 stdin / stdout 是 LSP 通道：子进程不能继承，Maven 的输出（尤其是失败时的
    // `[ERROR]`）写进 stdout 会把协议流弄坏，读 stdin 会吞掉客户端的消息
    command
        .current_dir(dir)
        .args(setup.cli_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn launcher(configured: Option<ConfiguredMaven>, dir: &Path) -> Command {
    if let Some(maven) = configured {
        let mut command = Command::new(maven.mvn);
        // Maven 3.5 之前的启动脚本优先用 `M2_HOME`，它可能指向另一个安装
        command.env("M2_HOME", &maven.install);
        command.env("MAVEN_HOME", &maven.install);
        return command;
    }
    if let Some(wrapper) = maven_wrapper(dir) {
        return wrapper_command(&wrapper);
    }
    // Windows 上 `Command` 只会补 `.exe`：批处理文件得写全名
    let on_path = || {
        std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| mvn_in(&dir, LAUNCHERS))
    };
    Command::new(if cfg!(windows) {
        on_path().unwrap_or_else(|| PathBuf::from("mvn.cmd"))
    } else {
        PathBuf::from("mvn")
    })
}

#[cfg(test)]
thread_local! {
    /// 单元测试里不真的运行 Maven，只记下当前线程想运行几次
    pub(crate) static MAVEN_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 代替 Maven：收到要运行的命令，返回它的标准输出
    pub(crate) static MAVEN_STUB: std::cell::RefCell<Option<MavenStub>> =
        const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub(crate) type MavenStub = Box<dyn FnMut(&Command) -> String>;

/// 取消后台运行的 Maven（见 [`crate::maven::DeferredMaven::run`]）。各个副本是同一个。
#[derive(Clone, Default, Debug)]
pub struct MavenCancel(Arc<CancelState>);

#[derive(Default, Debug)]
struct CancelState {
    cancelled: AtomicBool,
    /// 正在运行的 Maven
    child: Mutex<Option<Child>>,
}

thread_local! {
    /// 当前线程上运行的 Maven 由它取消
    static CANCEL: std::cell::RefCell<Option<MavenCancel>> = const { std::cell::RefCell::new(None) };
}

/// 当前线程的 Maven 运行已经取消。
pub(crate) fn maven_cancelled() -> bool {
    CANCEL.with_borrow(|cancel| cancel.as_ref().is_some_and(MavenCancel::is_cancelled))
}

/// The current thread runs Maven after the import, see [`MavenCancel::enter`].
pub(crate) fn maven_in_background() -> bool {
    CANCEL.with_borrow(Option::is_some)
}

pub(crate) struct CancelScope;

impl Drop for CancelScope {
    fn drop(&mut self) {
        CANCEL.set(None);
    }
}

impl MavenCancel {
    /// 结束正在运行的 Maven，之后的也不再运行。
    pub fn cancel(&self) {
        let mut child = self.child();
        self.0.cancelled.store(true, Ordering::SeqCst);
        if let Some(child) = child.as_mut() {
            kill(child);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// 返回值释放之前，当前线程上运行的 Maven 由它取消。
    pub(crate) fn enter(&self) -> CancelScope {
        CANCEL.set(Some(self.clone()));
        CancelScope
    }

    fn child(&self) -> MutexGuard<'_, Option<Child>> {
        self.0.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 和 [`Command::output`] 一样，但是可以取消。标准错误不能是管道。
    fn output(&self, command: &mut Command) -> std::io::Result<Output> {
        let cancelled = || std::io::Error::from(std::io::ErrorKind::Interrupted);
        let mut stdout = {
            let mut running = self.child();
            if self.is_cancelled() {
                return Err(cancelled());
            }
            let mut child = command.spawn()?;
            let stdout = child.stdout.take();
            *running = Some(child);
            stdout
        };
        let mut text = Vec::new();
        let read = stdout.as_mut().map(|out| out.read_to_end(&mut text));
        // 等的时候不能一直拿着锁，不然取消不了
        let status = loop {
            let mut running = self.child();
            let Some(child) = running.as_mut() else {
                return Err(cancelled());
            };
            match child.try_wait() {
                Ok(None) => {}
                result => {
                    *running = None;
                    break result?.ok_or_else(cancelled)?;
                }
            }
            drop(running);
            std::thread::sleep(Duration::from_millis(20));
        };
        read.transpose()?;
        Ok(Output {
            status,
            stdout: text,
            stderr: Vec::new(),
        })
    }
}

/// 运行 `command`，在后台运行 Maven 的线程上可以取消。
fn output_of(command: &mut Command) -> std::io::Result<Output> {
    match CANCEL.with_borrow(Clone::clone) {
        Some(cancel) => cancel.output(command),
        None => command.output(),
    }
}

/// Unix 上 `mvn` 和 `mvnw` 脚本最后都 `exec java`，结束它就是结束 Maven；Windows 上
/// `mvn.cmd` 另起一个进程，要连它一起结束。
fn kill(child: &mut Child) {
    if cfg!(windows) {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

/// 运行 Maven 并记日志：为什么运行、用了多久、结果。启动不了时返回 `None`。
pub(crate) fn run_maven(command: &mut Command, reason: &str) -> Option<ExitStatus> {
    let run = |command: &mut Command| Some(run_maven_now(command, reason)?.status);
    let status = run(command);
    if status.is_some_and(|status| status.success()) {
        return status;
    }
    without_broken_wrapper(command).map_or(status, |mut command| run(&mut command))
}

/// 和 [`run_maven`] 一样，返回 Maven 的标准输出（失败的原因写在里面）；启动不了时是空的。
pub(crate) fn run_maven_for_output(command: &mut Command, reason: &str) -> String {
    let run = |command: &mut Command| run_maven_now(command.stdout(Stdio::piped()), reason);
    let mut output = run(command);
    if !output.as_ref().is_some_and(|o| o.status.success()) {
        if let Some(mut command) = without_broken_wrapper(command) {
            output = run(&mut command);
        }
    }
    output.map_or_else(String::new, |output| {
        String::from_utf8_lossy(&output.stdout).into_owned()
    })
}

/// 和 [`run_maven`] 一样，返回失败的原因。
pub(crate) fn run_maven_for_reason(command: &mut Command, reason: &str) -> Option<String> {
    let succeeded = Cell::new(false);
    let run = |command: &mut Command| {
        with_reason(command, |command| {
            let output = run_maven_now(command, reason);
            succeeded.set(output.as_ref().is_some_and(|o| o.status.success()));
            output
        })
    };
    let failure = run(command);
    if succeeded.get() {
        return failure;
    }
    without_broken_wrapper(command).map_or(failure, |mut command| run(&mut command))
}

/// 输出写进文件而不是管道：Maven 留下的后台进程占着管道时会一直等下去。建不了文件时照
/// [`maven_command`] 设的丢弃，没有原因。
fn with_reason(
    command: &mut Command,
    run: impl FnOnce(&mut Command) -> Option<Output>,
) -> Option<String> {
    let mut files = output_file().zip(output_file());
    match files
        .as_ref()
        .map(|(out, err)| (out.try_clone(), err.try_clone()))
    {
        Some((Ok(out), Ok(err))) => {
            command.stdout(out).stderr(err);
        }
        _ => files = None,
    }
    let Some(output) = run(command) else {
        let program = command.get_program().to_string_lossy();
        return Some(base_db::tr!("无法运行 {program}", "Cannot run {program}"));
    };
    let (mut out, mut err) = files?;
    // 只有测试里的替身在这里才有输出
    let _ = out.write_all(&output.stdout);
    // Maven 的错误都在标准输出；标准错误里是启动脚本和 JVM 的，可能带着整条命令，不引用原文
    reported_error(lines(&mut out)).or_else(|| launcher_error(lines(&mut err)).map(str::to_owned))
}

fn output_file() -> Option<File> {
    let path = crate::maven::temporary_dir("mvn");
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    // 输出里可能有密码
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path).ok()?;
    // 打开之后就删掉，中途退出也不会留下
    let _ = std::fs::remove_file(&path);
    Some(file)
}

/// 从头开始的各行，每行只留开头的 [`LINE_LIMIT`] 字节。
fn lines(file: &mut File) -> impl Iterator<Item = String> + '_ {
    let _ = file.rewind();
    let mut reader = BufReader::new(file);
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        let mut start = reader.by_ref().take(LINE_LIMIT as u64);
        let read = start.read_until(b'\n', &mut line).ok()?;
        if read == LINE_LIMIT && !line.ends_with(b"\n") {
            reader.skip_until(b'\n').ok()?;
        }
        (read > 0).then(|| String::from_utf8_lossy(&line).into_owned())
    })
}

#[cfg(test)]
fn run_maven_now(command: &mut Command, _reason: &str) -> Option<Output> {
    if maven_cancelled() {
        return None;
    }
    MAVEN_RUNS.with(|runs| runs.set(runs.get() + 1));
    let stdout = MAVEN_STUB.with(|stub| Some(stub.borrow_mut().as_mut()?(command)))?;
    Some(Output {
        status: ExitStatus::default(),
        stdout: stdout.into_bytes(),
        stderr: Vec::new(),
    })
}

#[cfg(not(test))]
fn run_maven_now(command: &mut Command, reason: &str) -> Option<Output> {
    let line = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let dir = command
        .get_current_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_default();
    let start = std::time::Instant::now();
    let result = output_of(command);
    if maven_cancelled() {
        tracing::info!("mvn（{reason}）已取消：{line}（在 {dir}）");
        return None;
    }
    let ms = start.elapsed().as_millis();
    match &result {
        Ok(output) if output.status.success() => {
            tracing::info!("mvn（{reason}）用时 {ms} ms：{line}（在 {dir}）")
        }
        Ok(output) => {
            let status = output.status;
            tracing::warn!("mvn（{reason}）用时 {ms} ms，失败（{status}）：{line}（在 {dir}）")
        }
        Err(err) => tracing::warn!("无法运行 mvn（{reason}）：{err}：{line}（在 {dir}）"),
    }
    result.ok()
}

fn local_repository_in(settings: &str) -> Option<String> {
    let root = xml::parse(settings)?;
    let text = root.child_text("localRepository")?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// `MAVEN_OPTS` 里的 `-Dmaven.repo.local=...`。
fn repo_local_from_opts(opts: &str) -> Option<String> {
    fn unquote(arg: &str) -> &str {
        for quote in ['"', '\''] {
            if let Some(inner) = arg
                .strip_prefix(quote)
                .and_then(|arg| arg.strip_suffix(quote))
            {
                return inner;
            }
        }
        arg
    }

    // Quoting can enclose the entire JVM argument or just the property value.
    // Keep backslashes literal so Windows drive and UNC paths are not unescaped.
    let mut start = 0;
    let mut quote = None;
    for (at, ch) in opts
        .char_indices()
        .chain(std::iter::once((opts.len(), ' ')))
    {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            }
        } else if matches!(ch, '"' | '\'') && (start == at || opts[start..at].ends_with('=')) {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            let arg = unquote(&opts[start..at]);
            if let Some(value) = arg.strip_prefix("-Dmaven.repo.local=") {
                let value = unquote(value);
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
            start = at + ch.len_utf8();
        }
    }
    None
}

/// 展开 `${user.home}`、`${maven.home}` 和 `${env.NAME}`；不认识的占位符原样保留。
fn interpolate(raw: &str, home: &Path, install: Option<&Path>) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        let value = match name {
            "user.home" => Some(home.to_string_lossy().into_owned()),
            "maven.home" => install.map(|p| p.to_string_lossy().into_owned()),
            _ => name
                .strip_prefix("env.")
                .and_then(|var| std::env::var(var).ok()),
        };
        match value {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Maven 的安装目录（下面有 `conf/settings.xml` 的那一层）。
fn maven_installation() -> Option<PathBuf> {
    for var in ["MAVEN_HOME", "M2_HOME"] {
        if let Some(dir) = std::env::var_os(var).map(PathBuf::from) {
            if dir.join("conf/settings.xml").is_file() {
                return Some(dir);
            }
        }
    }
    mvn_on_path().iter().find_map(|exe| installation_of(exe))
}

/// 能直接运行的启动脚本。Maven 3.3 之前的版本在 Windows 上只有 `mvn.bat`。
const LAUNCHERS: &[&str] = if cfg!(windows) {
    &["mvn.cmd", "mvn.bat"]
} else {
    &["mvn"]
};

fn mvn_in(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// `PATH` 上的 `mvn`，先找到的在前。
fn mvn_on_path() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let names: &[&str] = if cfg!(windows) {
        &["mvn.cmd", "mvn.bat", "mvn"]
    } else {
        &["mvn"]
    };
    std::env::split_paths(&path)
        .filter_map(|dir| mvn_in(&dir, names))
        .collect()
}

/// 由 `mvn` 可执行文件推出安装目录：跟随符号链接后取 `bin` 的上一级；
/// Homebrew 的 `bin/mvn` 是个包装脚本，真正的安装在旁边的 `libexec` 里。
fn installation_of(exe: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let base = real.parent()?.parent()?;
    [base.to_path_buf(), base.join("libexec")]
        .into_iter()
        .find(|dir| dir.join("conf/settings.xml").is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_run_says_why_without_quoting_the_launcher() {
        let why = |unix: &str, windows: &str| {
            let (shell, option, script) = if cfg!(windows) {
                ("cmd", "/C", windows)
            } else {
                ("sh", "-c", unix)
            };
            with_reason(Command::new(shell).args([option, script]), |command| {
                command.output().ok()
            })
        };
        let error = why(
            "echo '[ERROR] s3cr3t' >&2; echo '[ERROR] no such parent'; exit 1",
            "echo [ERROR] s3cr3t>&2& echo [ERROR] no such parent& exit 1",
        );
        assert_eq!(
            error.as_deref(),
            Some("Maven 报告的第一个错误：no such parent")
        );
        let no_java = why(
            "echo 'The JAVA_HOME environment variable is not defined correctly, s3cr3t' >&2; exit 1",
            "echo The JAVA_HOME environment variable is not defined correctly, s3cr3t>&2& exit 1",
        );
        let expected = "JAVA_HOME environment variable is not defined correctly";
        assert_eq!(no_java.as_deref(), Some(expected));
        let options = why(
            "echo 'Picked up JAVA_TOOL_OPTIONS: -Dp=s3cr3t' >&2; echo '[DEBUG] s3cr3t'; exit 1",
            "echo Picked up JAVA_TOOL_OPTIONS: -Dp=s3cr3t>&2& echo [DEBUG] s3cr3t& exit 1",
        );
        assert_eq!(options, None);
        if cfg!(unix) {
            let start = std::time::Instant::now();
            let late = "yes 'a line' | head -n 900000; head -c 16000000 /dev/zero; echo; \
                        echo '[ERROR] late'; sleep 60 & exit 1";
            assert_eq!(
                why(late, "").as_deref(),
                Some("Maven 报告的第一个错误：late")
            );
            assert!(
                start.elapsed().as_secs() < 50,
                "waited for a background process"
            );
        }
        let mut absent = Command::new("/nonexistent/mvn");
        let absent = with_reason(&mut absent, |command| command.output().ok());
        assert_eq!(absent.as_deref(), Some("无法运行 /nonexistent/mvn"));

        // The files are gone; other tests may have one open for a moment
        let prefix = format!("java-analyzer-mvn-{}-", std::process::id());
        let left = || {
            let mut entries = std::fs::read_dir(std::env::temp_dir()).unwrap().flatten();
            entries.any(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        };
        assert!((0..500).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            !left()
        }));
    }

    /// Scripts and profiles may depend on them.
    #[test]
    fn maven_sees_the_whole_environment() {
        let setup = ResolvedSetup {
            repo: PathBuf::new(),
            settings: None,
            profiles: Vec::new(),
        };
        let command = maven_command(Path::new("/"), &setup);
        assert!(command.get_envs().all(|(_, value)| value.is_some()));
    }

    #[test]
    fn reads_local_repository_element() {
        let settings = r#"<?xml version="1.0"?>
<settings xmlns="http://maven.apache.org/SETTINGS/1.0.0">
  <!-- <localRepository>/commented/out</localRepository> -->
  <localRepository>
    D:\repo\maven
  </localRepository>
</settings>"#;
        assert_eq!(
            local_repository_in(settings).as_deref(),
            Some(r"D:\repo\maven")
        );
        assert_eq!(local_repository_in("<settings></settings>"), None);
        // Windows 上保存的 settings.xml 可能以 UTF-8 BOM 开头
        assert_eq!(
            local_repository_in(
                "\u{feff}<settings><localRepository>/data/m2</localRepository></settings>"
            )
            .as_deref(),
            Some("/data/m2")
        );
    }

    #[test]
    fn repo_local_from_maven_opts() {
        assert_eq!(
            repo_local_from_opts("-Xmx1g -Dmaven.repo.local=/data/m2 -B").as_deref(),
            Some("/data/m2")
        );
        assert_eq!(repo_local_from_opts("-Xmx1g"), None);
    }

    #[test]
    fn repo_local_from_quoted_maven_opts() {
        for (opts, expected) in [
            (
                r#"-Xmx1g -Dmaven.repo.local="C:\Program Files\Maven Repo" -ea"#,
                r"C:\Program Files\Maven Repo",
            ),
            (
                r#""-Dmaven.repo.local=\\server\shared repo\m2" -ea"#,
                r"\\server\shared repo\m2",
            ),
            (
                "-Dmaven.repo.local='/data/with spaces/m2'",
                "/data/with spaces/m2",
            ),
            (
                r#"-Dmessage="ignored -Dmaven.repo.local=/wrong" -Dmaven.repo.local="" -Dmaven.repo.local="/real repo" -Dmaven.repo.local=/later"#,
                "/real repo",
            ),
            ("-Dmaven.repo.local=/home/O'Neil/m2", "/home/O'Neil/m2"),
        ] {
            assert_eq!(repo_local_from_opts(opts).as_deref(), Some(expected));
        }
        assert_eq!(
            repo_local_from_opts(r#"-Dmaven.repo.local="unterminated"#),
            None
        );
    }

    #[test]
    fn interpolates_known_placeholders() {
        let home = Path::new("/home/u");
        let install = Path::new("/opt/maven");
        assert_eq!(
            interpolate("${user.home}/.m2/custom", home, Some(install)),
            "/home/u/.m2/custom"
        );
        assert_eq!(
            interpolate("${maven.home}/repo", home, Some(install)),
            "/opt/maven/repo"
        );
        assert_eq!(interpolate("${unknown}/x", home, None), "${unknown}/x");
    }

    #[test]
    fn global_settings_are_read_after_user_settings() {
        let dir = std::env::temp_dir().join(format!("ja-maven-settings-{}", std::process::id()));
        let home = dir.join("home");
        let install = dir.join("maven");
        std::fs::create_dir_all(install.join("conf")).unwrap();
        std::fs::create_dir_all(install.join("bin")).unwrap();
        std::fs::write(install.join("bin/mvn"), "").unwrap();
        std::fs::write(
            install.join("conf/settings.xml"),
            "<settings><localRepository>/global/repo</localRepository></settings>",
        )
        .unwrap();

        // 只有全局配置
        let files = settings_files(&home, None, Some(&install));
        assert_eq!(files, vec![install.join("conf/settings.xml")]);
        assert_eq!(
            installation_of(&install.join("bin/mvn")),
            Some(std::fs::canonicalize(&install).unwrap())
        );

        // 用户配置优先
        std::fs::create_dir_all(home.join(".m2")).unwrap();
        std::fs::write(home.join(".m2/settings.xml"), "<settings></settings>").unwrap();
        let files = settings_files(&home, None, Some(&install));
        assert_eq!(files[0], home.join(".m2/settings.xml"));
        // 用户配置里没有 localRepository 时落到全局的
        let found = files
            .iter()
            .find_map(|f| local_repository_in(&std::fs::read_to_string(f).unwrap()));
        assert_eq!(found.as_deref(), Some("/global/repo"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn env(home: &Path, install: Option<&Path>, maven_opts: Option<&str>) -> Environment {
        Environment {
            home: home.to_path_buf(),
            install: install.map(Path::to_path_buf),
            maven_opts: maven_opts.map(str::to_owned),
        }
    }

    #[test]
    fn explicit_settings_file_replaces_user_settings() {
        let dir = std::env::temp_dir().join(format!("ja-maven-explicit-{}", std::process::id()));
        let home = dir.join("home");
        // PATH 上的 Maven 安装和 ~/.m2 都没有 localRepository，真正的仓库写在另一个安装的配置里
        let path_install = dir.join("apache-maven-3.9.6");
        let other_install = dir.join("apache-maven-3.8.4");
        std::fs::create_dir_all(home.join(".m2")).unwrap();
        std::fs::create_dir_all(path_install.join("conf")).unwrap();
        std::fs::create_dir_all(other_install.join("conf")).unwrap();
        std::fs::write(home.join(".m2/settings.xml"), "<settings/>").unwrap();
        std::fs::write(path_install.join("conf/settings.xml"), "<settings/>").unwrap();
        let other_settings = other_install.join("conf/settings.xml");
        std::fs::write(
            &other_settings,
            "<settings><localRepository>${maven.home}/repository</localRepository></settings>",
        )
        .unwrap();
        let env = env(&home, Some(&path_install), None);

        // 什么都没指定：落到 ~/.m2/repository
        let auto = resolve(&MavenSetup::default(), &env);
        assert_eq!(auto.repo, home.join(".m2/repository"));
        assert_eq!(auto.settings, None);

        // 指定设置文件：读它的 localRepository，`${maven.home}` 是它所在的安装
        let explicit = MavenSetup {
            home: None,
            settings: Some(other_settings.clone()),
            local_repository: None,
            profiles: Vec::new(),
        };
        let resolved = resolve(&explicit, &env);
        assert_eq!(resolved.repo, other_install.join("repository"));
        assert_eq!(resolved.settings.as_deref(), Some(other_settings.as_path()));
        let mut repo_arg = OsString::from("-Dmaven.repo.local=");
        // 和上面的 `repo` 是同一个路径；Windows 上插值出来的 `/` 原样保留
        repo_arg.push(&resolved.repo);
        assert_eq!(
            resolved.cli_args(),
            vec![
                OsString::from("-s"),
                other_settings.clone().into_os_string(),
                repo_arg
            ]
        );

        // MAVEN_OPTS 的 -Dmaven.repo.local 和 Maven 一样优先于设置文件
        let with_opts = resolve(
            &explicit,
            &self::env(
                &home,
                Some(&path_install),
                Some("-Dmaven.repo.local=/opts/repo"),
            ),
        );
        assert_eq!(with_opts.repo, PathBuf::from("/opts/repo"));

        // 显式指定的本地仓库优先于一切
        let both = MavenSetup {
            home: None,
            settings: Some(other_settings.clone()),
            local_repository: Some(PathBuf::from("${user.home}/repo")),
            profiles: vec!["dev".to_owned(), "!ci".to_owned()],
        };
        let resolved = resolve(&both, &env);
        assert_eq!(resolved.repo, home.join("repo"));
        assert_eq!(resolved.profile_args(), ["-P", "dev,!ci"]);
        assert_eq!(resolved.settings.as_deref(), Some(other_settings.as_path()));

        // 不存在的设置文件不传给 mvn，仓库照常自动发现
        let missing = MavenSetup {
            home: None,
            settings: Some(dir.join("nope.xml")),
            local_repository: None,
            profiles: Vec::new(),
        };
        let resolved = resolve(&missing, &env);
        assert_eq!(resolved.settings, None);
        assert_eq!(resolved.repo, home.join(".m2/repository"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<activeProfile>` 是一个 id 的原文：没有 `-P` 的逗号分隔和 `!` 停用。有一份设置读不准、或者选项可能换掉
    /// 设置文件、或者不知道实际运行哪个安装（Maven Wrapper、shim）时一个都不激活
    #[test]
    fn active_profile_ids_and_files() {
        let dir = std::env::temp_dir().join(format!("ja-active-profiles-{}", std::process::id()));
        let write = |name: &str, content: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        };
        let settings = |ids: &[&str]| {
            let ids: String = ids
                .iter()
                .map(|id| format!("<activeProfile>{id}</activeProfile>"))
                .collect();
            format!("<settings><activeProfiles>{ids}</activeProfiles></settings>")
        };
        let user = "home/.m2/settings.xml";
        let plain = settings(&["\n a \n", "", "\u{a0}", "b,c", "!d"]);
        write(user, &plain);
        write("maven/conf/settings.xml", &settings(&["global"]));
        write(&format!("wrapped/{WRAPPER}"), "");
        PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        let ids = |root: &str, args: &[&str]| -> Vec<String> {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            settings_profiles(&dir.join(root), &args, Some(&dir.join(root)))
                .unwrap_or_default()
                .active
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        let all = ["a", "b,c", "!d", "global"];
        assert_eq!(ids("w", &["-B", "-ntp", "-Dx=-s", "-P!z"]), all);
        assert!(ids("wrapped/app", &[]).is_empty());
        for option in [
            "-sx",
            "--settings=x",
            "-gs",
            "-strict-checksums",
            "-P=!a",
            "-activate-profiles=!a",
        ] {
            assert!(ids("w", &[option]).is_empty(), "{option}");
        }
        for unclear in [
            settings(&["a", "${env.X}"]),
            settings(&["a", "\u{e9}"]),
            "<settings xmlns:s='u'><s:activeProfiles/></settings>".to_owned(),
            "not xml".to_owned(),
        ] {
            write(user, &unclear);
            assert!(ids("w", &[]).is_empty(), "{unclear}");
        }
        write(user, &plain);
        write("maven/lib/maven-core-3.9.16.jar", "");
        let maven4 = "maven/lib/maven-core-4.0.0-rc-7.jar";
        write(maven4, "");
        assert!(ids("w", &[]).is_empty());
        std::fs::remove_file(dir.join(maven4)).unwrap();
        assert_eq!(ids("w", &[]), all);
        write("w/.mvn/jvm.config", "-Xmx1g -Duser.home=/x");
        assert!(ids("w", &[]).is_empty());
        let home = dir.join("home");
        let redirected = |name: &str, value: &str| {
            settings_redirected(&[], None, &home, |var| {
                if var == name { value } else { "" }.to_owned()
            })
        };
        assert!(redirected("MAVEN_ARGS", "-B -s x"));
        assert!(redirected("MAVEN_OPTS", "-Duser.home=/x"));
        assert!(redirected("JDK_JAVA_OPTIONS", "-Dmaven.conf=/x"));
        assert!(redirected("_JAVA_OPTIONS", "-Duser.home=/x"));
        assert!(redirected("MAVEN_DEBUG_OPTS", "-Duser.home=/x"));
        assert!(redirected("MAVEN_ARGS", "-B -P!a"));
        let maven = dir.join("maven");
        let m2_home = maven.join("conf/..");
        let shim = dir.join("shims/mvn");
        assert_eq!(running_installation(Some(&shim), Some(maven.clone())), None);
        assert_eq!(
            running_installation(Some(&maven.join("bin/mvn")), None).as_ref(),
            Some(&maven)
        );
        assert!(!is_other_installation("", &maven));
        assert!(!is_other_installation(m2_home.to_str().unwrap(), &maven));
        assert!(is_other_installation(home.to_str().unwrap(), &maven));
        assert!(!redirected("MAVEN_OPTS", "-Xmx1g -Dmaven.repo.local=/x"));
        for rc in [".mavenrc", "mavenrc_pre.cmd"] {
            write(&format!("home/{rc}"), "MAVEN_ARGS=\"-s x\"");
            assert!(redirected("", ""), "{rc}");
            std::fs::remove_file(home.join(rc)).unwrap();
        }
        PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configured_home_wins_over_the_wrapper() {
        let dir = std::env::temp_dir().join(format!("ja-maven-home-{}", std::process::id()));
        let install = dir.join("maven");
        let write = |path: PathBuf| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "<settings/>").unwrap();
            path
        };
        write(install.join("conf/settings.xml"));
        let wrapper = write(dir.join(WRAPPER));
        let setup = |home: &Path| MavenSetup {
            home: Some(home.to_path_buf()),
            ..MavenSetup::default()
        };
        // 目录里没有启动脚本、没有填：和没有指定一样
        for home in [install.as_path(), Path::new("")] {
            let configured = ConfiguredMaven::find(&setup(home));
            assert_eq!(configured, None);
            // 这个文件没有执行权限，Unix 上交给 `sh`
            let command = launcher(configured, &dir);
            assert!(
                command.get_program() == wrapper
                    || command.get_args().next() == Some(wrapper.as_os_str())
            );
        }
        let real = |path: &Path| std::fs::canonicalize(path).unwrap();
        for name in LAUNCHERS.iter().rev() {
            let mvn = write(install.join("bin").join(name));
            let configured = ConfiguredMaven::find(&setup(&install)).unwrap();
            assert_eq!(configured.mvn, mvn);
            assert_eq!(real(&configured.install), real(&install));
            let expected = configured.install.clone();
            let command = launcher(Some(configured), &dir);
            assert_eq!(command.get_program(), mvn);
            for var in ["M2_HOME", "MAVEN_HOME"] {
                assert!(command
                    .get_envs()
                    .any(|(name, value)| name == var && value == Some(expected.as_os_str())));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没有执行权限的交给 `sh`；跑不起来的换成上一层的 Maven，命令的其余部分不变。Maven 自己失败，
    /// 或者上一层的也跑不起来时不换。
    #[cfg(unix)]
    #[test]
    fn a_wrapper_that_cannot_run_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ja-broken-wrapper-{}", std::process::id()));
        let wrapper = |name: &str, script: &str, mode: u32| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("mvnw");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            (dir, path)
        };
        let command = |dir: &Path| {
            let mut command = launcher(None, dir);
            command.current_dir(dir).arg("-q").env("JA_TEST", "1");
            command
        };
        let args = |command: &Command| -> Vec<std::ffi::OsString> {
            command.get_args().map(ToOwned::to_owned).collect()
        };
        // 替身没有设置时每次运行都失败
        let runs = |dir: &Path| {
            let before = MAVEN_RUNS.with(std::cell::Cell::get);
            let failure = run_maven_for_reason(&mut command(dir), "test").unwrap();
            (MAVEN_RUNS.with(std::cell::Cell::get) - before, failure)
        };
        let only_version = "#!/bin/sh\n[ \"$1\" = -v ]\n";
        let crlf = "#!/bin/sh\r\nexit 1\r\n";
        for mode in [0o755, 0o644] {
            let (dir, path) = wrapper(&format!("works-{mode:o}"), only_version, mode);
            let first = command(&dir);
            if mode == 0o644 {
                assert_eq!(first.get_program(), "sh");
                assert_eq!(args(&first), [path.as_os_str(), "-q".as_ref()]);
            } else {
                assert_eq!(first.get_program(), path);
            }
            assert!(without_broken_wrapper(&first).is_none());
            assert_eq!(runs(&dir).0, 1);
            assert_eq!(maven_wrapper(&dir), Some(path));

            let above = wrapper(&format!("above-{mode:o}"), only_version, 0o755).1;
            let (dir, path) = wrapper(&format!("above-{mode:o}/broken"), crlf, mode);
            let first = command(&dir);
            assert_eq!(maven_wrapper(&dir), Some(path));
            let (times, failure) = runs(&dir);
            assert_eq!(times, 2);
            assert!(failure.ends_with(above.to_str().unwrap()), "{failure}");
            assert_eq!(maven_wrapper(&dir), Some(above.clone()));
            // 另一个线程在这之前就准备好的命令
            let other = without_broken_wrapper(&first).unwrap();
            assert_eq!(other.get_program(), above);
            assert_eq!(args(&other), ["-q"]);
            assert_eq!(other.get_current_dir(), Some(dir.as_path()));
            assert!(other
                .get_envs()
                .any(|(name, value)| name == "JA_TEST" && value.is_some()));

            wrapper(&format!("both-{mode:o}"), crlf, mode);
            let (dir, path) = wrapper(&format!("both-{mode:o}/broken"), crlf, mode);
            assert_eq!(runs(&dir).0, 1);
            assert_eq!(maven_wrapper(&dir), Some(path));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_setup_overrides_client_setup_per_field() {
        let project = MavenSetup {
            home: Some(PathBuf::from("/project/maven")),
            settings: None,
            local_repository: Some(PathBuf::from("/project/repo")),
            profiles: Vec::new(),
        };
        let client = MavenSetup {
            home: Some(PathBuf::from("/client/maven")),
            settings: Some(PathBuf::from("/client/settings.xml")),
            local_repository: Some(PathBuf::from("/client/repo")),
            profiles: vec!["dev".to_owned()],
        };
        assert_eq!(
            project.or(&client),
            MavenSetup {
                home: Some(PathBuf::from("/project/maven")),
                settings: Some(PathBuf::from("/client/settings.xml")),
                local_repository: Some(PathBuf::from("/project/repo")),
                profiles: vec!["dev".to_owned()],
            }
        );
    }
}
