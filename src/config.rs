use crate::process::is_older;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::read_to_string;
use std::path::PathBuf;
use tera::Tera;

pub static TOML_FILENAME: &str = "splat.toml";

#[derive(Clone, Serialize, Deserialize)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub widths: Vec<u32>,
    #[serde(default)]
    pub avif: bool,
}

impl Thumbnail {
    /// Return the configured widths scaled to the thumbnail aspect ratio.
    pub fn dimensions(&self) -> Vec<(u32, u32)> {
        let mut widths = if self.widths.is_empty() {
            vec![self.width]
        } else {
            self.widths.clone()
        };

        widths.retain(|width| *width > 0);

        if !widths.contains(&self.width) {
            widths.push(self.width);
        }

        widths.sort_unstable();
        widths.dedup();

        widths
            .into_iter()
            .map(|width| {
                let height = if width == self.width || self.width == 0 {
                    self.height
                } else {
                    ((u64::from(width) * u64::from(self.height) + u64::from(self.width) / 2)
                        / u64::from(self.width)) as u32
                };

                (width, height)
            })
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
pub struct Resize {
    pub width: u32,
    pub height: u32,
}

/// Generate `output` from `input` via the `command` which must contain Makefile style $@ and $< to
/// reference them. `output` is only re-generated when older than `input`.
#[derive(Serialize, Deserialize, Debug)]
pub struct Process {
    /// Input path passed to the `command`.
    input: PathBuf,
    /// Output path passed to the `command`.
    output: PathBuf,
    /// Command to execute to generate `output`, expands $@ to `output` and $< to `input`.
    command: String,
}

#[derive(Serialize, Deserialize)]
pub struct Theme {
    pub path: PathBuf,
    pub process: Option<Vec<Process>>,
}

#[derive(Serialize, Deserialize)]
pub struct Site {
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub url: String,
}

fn default_lang() -> String {
    String::from("en")
}

impl Default for Site {
    fn default() -> Self {
        Self {
            lang: default_lang(),
            title: String::new(),
            description: String::new(),
            url: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Toml {
    pub input: PathBuf,
    pub output: PathBuf,
    pub theme: Theme,
    pub thumbnail: Thumbnail,
    pub resize: Option<Resize>,
    #[serde(default)]
    pub site: Site,
}

pub struct Config {
    pub toml: Toml,
    pub templates: Tera,
    pub static_path: Option<PathBuf>,
}

impl Config {
    pub fn read() -> Result<Self> {
        let toml: Toml = toml::from_str(
            &read_to_string(TOML_FILENAME).context(format!("Could not open {}", TOML_FILENAME))?,
        )
        .context(format!("{} seem to be broken", TOML_FILENAME))?;

        Config::try_from(toml)
    }
}

impl TryFrom<Toml> for Config {
    type Error = anyhow::Error;

    fn try_from(toml: Toml) -> Result<Self, Self::Error> {
        let theme_path = toml.theme.path.join("templates");
        let mut templates = tera::Tera::new(&theme_path.join("*.html").to_string_lossy())
            .context(format!("Could not load templates from {:?}", theme_path))?;

        templates.autoescape_on(vec![".html"]);

        let static_path = toml.theme.path.join("static");
        let static_path = static_path.exists().then_some(static_path);

        Ok(Config {
            toml,
            templates,
            static_path,
        })
    }
}

impl Process {
    /// Expand $< and $@ and run the command.
    pub fn run(&self) -> Result<()> {
        if self.output.exists() && !is_older(&self.output, &self.input)? {
            return Ok(());
        }

        let input = self.input.as_os_str();
        let output = self.output.as_os_str();
        let mut split = self.command.split(' ');

        let program = split.next().ok_or_else(|| anyhow!("no program given"))?;

        let args = split
            .map(|part| match part {
                "$<" => input,
                "$@" => output,
                part => OsStr::new(part),
            })
            .collect::<Vec<_>>();

        print!("  Running {program} ...");
        let output = std::process::Command::new(program).args(args).output()?;

        if output.status.success() {
            println!("\x1B[2K\r\x1B[0;32m✔\x1B[0;m {program} finished successfully");
        }

        Ok(())
    }
}
