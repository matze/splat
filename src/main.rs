mod config;
mod metadata;
mod process;

use anyhow::{anyhow, Result};
use clap::Parser;
use config::Config;
use exif::{Reader, Tag};
use metadata::Metadata;
use process::{copy_recursively, is_older, process, Process};
use rayon::prelude::*;
use serde::Serialize;
use std::fmt::Write as FmtWrite;
use std::fs::{create_dir_all, read_dir, write, File};
use std::io::{self, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::thread;

#[derive(Parser)]
#[clap(name = "splat", about = "Static photo gallery generator")]
enum Commands {
    #[clap(about = "Build static gallery", visible_alias = "b")]
    Build,

    #[clap(
        about = "Create new splat.toml config and example theme",
        visible_alias = "n"
    )]
    New,
}

/// Image item to process.
pub struct Item {
    /// Source image.
    from: PathBuf,
    /// Target image.
    to: PathBuf,
    /// Thumbnail generated from `from`.
    thumbnail: PathBuf,
}

/// A [`Collection`] contains either other [`Collection`]s or a bunch of [`Item`]s.
struct Collection {
    path: PathBuf,
    /// Child collections.
    collections: Vec<Collection>,
    /// Image items.
    items: Vec<Item>,
    /// Parsed metadata from index.md's.
    metadata: Metadata,
    /// Path to the process thumbnail.
    thumbnail: PathBuf,
}

/// A fullsize image, its thumbnail and its image dimensions as used in the HTML templates.
#[derive(Clone, Serialize)]
struct Image {
    /// URL-encoded path to the image.
    path: String,
    /// Accessible image description.
    alt: String,
    /// Caption shown in the lightbox.
    caption: String,
    /// Capture date from EXIF metadata.
    date: Option<String>,
    /// URL-encoded path to the thumbnail.
    thumbnail: String,
    /// Responsive thumbnail candidates.
    srcset: String,
    /// Responsive AVIF thumbnail candidates.
    avif_srcset: String,
    /// Width of the image.
    width: u32,
    /// Height of the image.
    height: u32,
}

/// Individual subcollection.
#[derive(Clone, Serialize)]
struct Child<'a> {
    /// URL-encoded path to the collection.
    path: String,
    /// URL-encoded collection thumbnail.
    thumbnail: String,
    /// Responsive thumbnail candidates.
    srcset: String,
    /// Responsive AVIF thumbnail candidates.
    avif_srcset: String,
    /// Title of the collection.
    title: &'a str,
}

/// A breadcrumb link.
#[derive(Serialize)]
struct Link<'a> {
    title: &'a str,
    path: String,
}

/// Context passed to the tera template.
#[derive(Serialize)]
struct Output<'a> {
    /// Title of the collection.
    title: &'a str,
    /// Description of the collection.
    description: &'a str,
    /// Breadcrumb links leading to this collection.
    breadcrumbs: Vec<Link<'a>>,
    /// Subcollections.
    children: Vec<Child<'a>>,
    /// Images part of this collection.
    images: Vec<Image>,
}

fn encode_path_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());

    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }

    encoded
}

fn encode_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(segment) => Some(encode_path_segment(&segment.to_string_lossy())),
            Component::CurDir => Some(String::from(".")),
            Component::ParentDir => Some(String::from("..")),
            Component::RootDir | Component::Prefix(_) => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Default)]
struct ImageMetadata {
    description: Option<String>,
    date: Option<String>,
}

fn read_image_metadata(path: &Path) -> ImageMetadata {
    let Ok(file) = File::open(path) else {
        return ImageMetadata::default();
    };
    let Ok(exif) = Reader::new().read_from_container(&mut BufReader::new(file)) else {
        return ImageMetadata::default();
    };

    let description = exif
        .fields()
        .find(|field| field.tag == Tag::ImageDescription)
        .map(|field| field.display_value().with_unit(&exif).to_string())
        .map(|description| description.trim().trim_matches('"').trim().to_owned())
        .filter(|description| !description.is_empty());

    let date = exif
        .fields()
        .find(|field| field.tag.number() == Tag::DateTimeOriginal.number())
        .or_else(|| {
            exif.fields()
                .find(|field| field.tag.number() == Tag::DateTime.number())
        })
        .map(|field| field.display_value().with_unit(&exif).to_string())
        .map(|date| date.trim().trim_matches('"').trim().to_owned())
        .filter(|date| !date.is_empty() && date != "unknown");

    ImageMetadata { description, date }
}

fn humanize_filename(filename: &str) -> String {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);

    let mut humanized = String::with_capacity(stem.len());
    let mut capitalize = true;

    for character in stem.chars() {
        if matches!(character, '-' | '_') {
            if !humanized.ends_with(' ') {
                humanized.push(' ');
            }
            capitalize = true;
        } else if capitalize {
            humanized.extend(character.to_uppercase());
            capitalize = false;
        } else {
            humanized.push(character);
        }
    }

    let humanized = humanized.trim();
    if humanized.is_empty() {
        String::from("Photo")
    } else {
        humanized.to_owned()
    }
}

fn thumbnail_srcset_with_format(base: &Path, config: &Config, avif: bool) -> String {
    if avif && !config.toml.thumbnail.avif {
        return String::new();
    }

    let parent = base.parent().unwrap_or_else(|| Path::new(""));
    let filename = base
        .file_name()
        .unwrap_or_else(|| Path::new("").as_os_str());

    config
        .toml
        .thumbnail
        .dimensions()
        .into_iter()
        .map(|(width, _)| {
            let path = if width == config.toml.thumbnail.width {
                base.to_path_buf()
            } else {
                parent.join(width.to_string()).join(filename)
            };

            let path = if avif {
                path.with_extension("avif")
            } else {
                path
            };

            format!("{} {}w", encode_path(&path), width)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn thumbnail_srcset(base: &Path, config: &Config) -> String {
    thumbnail_srcset_with_format(base, config, false)
}

fn thumbnail_avif_srcset(base: &Path, config: &Config) -> String {
    thumbnail_srcset_with_format(base, config, true)
}

/// Compute breadcrumb links from a list of strings.
fn breadcrumbs_to_links(breadcrumbs: &[String]) -> Vec<Link<'_>> {
    let mut path = String::from(".");

    let mut links: Vec<_> = breadcrumbs
        .iter()
        .rev()
        .map(|breadcrumb| {
            let link = Link {
                title: breadcrumb,
                path: encode_path(Path::new(&path)),
            };
            path = format!("{}/..", path);
            link
        })
        .collect();

    links.reverse();
    links
}

fn canonical_url(site_url: &str, path: &Path) -> Option<String> {
    if site_url.is_empty() {
        return None;
    }

    let base = site_url.trim_end_matches('/');
    let path = encode_path(path);

    Some(if path.is_empty() {
        format!("{base}/")
    } else {
        format!("{base}/{path}/")
    })
}

fn output_path_to_root(output: &Path) -> PathBuf {
    let mut path = PathBuf::new();

    for _ in 1..output.iter().count() {
        path = path.join("..");
    }

    path
}

impl Image {
    fn new(item: &Item, config: &Config) -> Result<Self> {
        let (width, height) = image::image_dimensions(&item.to)?;

        let path = item
            .to
            .file_name()
            .ok_or_else(|| anyhow!("{:?} is not a file", item.to))?
            .to_str()
            .ok_or_else(|| anyhow!("Failed to stringify {:?}", item.to))?;

        let thumbnail = PathBuf::from("thumbnails").join(
            item.thumbnail
                .file_name()
                .ok_or_else(|| anyhow!("{:?} has no file name", item.thumbnail))?,
        );
        let metadata = read_image_metadata(&item.from);
        let alt = metadata
            .description
            .clone()
            .unwrap_or_else(|| humanize_filename(path));

        Ok(Self {
            srcset: thumbnail_srcset(&thumbnail, config),
            avif_srcset: thumbnail_avif_srcset(&thumbnail, config),
            thumbnail: encode_path(&thumbnail),
            path: encode_path_segment(path),
            alt,
            caption: metadata.description.unwrap_or_default(),
            date: metadata.date,
            width,
            height,
        })
    }
}

impl Item {
    fn new(path: PathBuf, config: &Config) -> Result<Self> {
        let to = config
            .toml
            .output
            .join(path.strip_prefix(&config.toml.input)?);

        Ok(Self {
            thumbnail: to
                .parent()
                .ok_or_else(|| anyhow!("No parent"))?
                .join("thumbnails")
                .join(path.file_name().ok_or_else(|| anyhow!("Path ends in .."))?),
            to,
            from: path,
        })
    }

    fn thumbnail_variants(&self, config: &Config) -> Vec<(u32, u32, PathBuf)> {
        let parent = self.thumbnail.parent().unwrap_or_else(|| Path::new(""));
        let filename = self.thumbnail.file_name().unwrap_or_default();

        config
            .toml
            .thumbnail
            .dimensions()
            .into_iter()
            .map(|(width, height)| {
                let path = if width == config.toml.thumbnail.width {
                    self.thumbnail.clone()
                } else {
                    parent.join(width.to_string()).join(filename)
                };

                (width, height, path)
            })
            .collect()
    }

    fn avif_thumbnail_variants(&self, config: &Config) -> Vec<(u32, u32, PathBuf)> {
        if !config.toml.thumbnail.avif {
            return Vec::new();
        }

        self.thumbnail_variants(config)
            .into_iter()
            .map(|(width, height, thumbnail)| (width, height, thumbnail.with_extension("avif")))
            .collect()
    }

    fn needs_update(&self, config: &Config) -> bool {
        let variants = self.thumbnail_variants(config);
        let avif_variants = self.avif_thumbnail_variants(config);

        !self.to.exists()
            || is_older(&self.to, &self.from).unwrap_or_default()
            || variants
                .iter()
                .chain(avif_variants.iter())
                .any(|(_, _, thumbnail)| {
                    !thumbnail.exists() || is_older(thumbnail, &self.from).unwrap_or(true)
                })
    }
}

impl<'a> Child<'a> {
    fn from(collection: &'a Collection, config: &Config) -> Result<Self> {
        let path = collection
            .path
            .parent()
            .ok_or_else(|| anyhow!("{:?} has no parent", collection.path))?;

        let filename = collection
            .thumbnail
            .file_name()
            .ok_or_else(|| anyhow!("{:?} has no filename", collection.thumbnail))?;

        let thumbnail = collection
            .thumbnail
            .strip_prefix(path)?
            .parent()
            .ok_or_else(|| anyhow!("{:?} has no parent", collection.thumbnail))?
            .join("thumbnails")
            .join(filename);

        let subdir = collection
            .path
            .file_name()
            .ok_or_else(|| anyhow!("{:?} has no filename", collection.path))?
            .to_string_lossy()
            .to_string();

        Ok(Self {
            srcset: thumbnail_srcset(&thumbnail, config),
            avif_srcset: thumbnail_avif_srcset(&thumbnail, config),
            thumbnail: encode_path(&thumbnail),
            path: encode_path_segment(&subdir),
            title: &collection.metadata.title,
        })
    }
}

impl Collection {
    fn new(current: &Path, config: &Config) -> Result<Option<Self>> {
        let collections: Vec<Collection> = read_dir(current)?
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .map(|entry| Collection::new(&entry.path(), config))
            .filter_map(Result::ok)
            .flatten()
            .collect();

        let items: Vec<Item> = read_dir(current)?
            .filter_map(Result::ok)
            .filter(|e| {
                e.path().is_file()
                    && e.path().extension().is_some_and(|ext| {
                        ext == "JPG" || ext == "jpg" || ext == "JPEG" || ext == "jpeg"
                    })
            })
            .map(|e| Item::new(e.path(), config))
            .collect::<Result<Vec<_>>>()?;

        if items.is_empty() && collections.is_empty() {
            return Ok(None);
        }

        let metadata = Metadata::from_path(current)?;

        // Determine thumbnail for this collection. We prioritize the one specified in the metadata
        // over the first item in this collection over the thumbnail of the first child collection.
        let thumbnail = metadata
            .thumbnail
            .as_ref()
            .cloned()
            .or_else(|| {
                items
                    .first()
                    .map_or(collections.first().map(|c| c.thumbnail.clone()), |item| {
                        Some(item.from.clone())
                    })
            })
            .ok_or_else(|| anyhow!("No thumbnail path"))?;

        Ok(Some(Collection {
            path: current.to_owned(),
            collections,
            items,
            metadata,
            thumbnail,
        }))
    }

    /// Return all items from this and all sub collections.
    fn items(&self) -> Vec<&Item> {
        let mut items: Vec<_> = self.items.iter().collect();

        for child in &self.collections {
            items.extend(child.items());
        }

        items
    }
}

/// Build the gallery and all required assets.
fn build(config: &Config) -> Result<()> {
    if !config.toml.input.exists() {
        return Err(anyhow!("{:?} does not exist", config.toml.input));
    }

    if !config.toml.output.exists() {
        create_dir_all(&config.toml.output)?;
    }

    if let Some(static_path) = config.static_path.as_ref() {
        print!("  Copying static data ...");
        copy_recursively(static_path, &config.toml.output)?;
        println!("\x1B[2K\r\x1B[0;32m✔\x1B[0;m Copied static data");
    }

    if let Some(processes) = &config.toml.theme.process {
        for process in processes {
            process.run()?;
        }
    }

    let collection =
        Collection::new(&config.toml.input, config)?.ok_or_else(|| anyhow!("No images found"))?;

    let items = collection
        .items()
        .into_iter()
        .filter(|item| item.needs_update(config))
        .collect::<Vec<_>>();

    let num_items = items.len();
    let (sender, receiver) = mpsc::channel::<Result<()>>();

    let processes = items
        .into_iter()
        .map(|item| Process {
            config,
            item,
            sender: sender.clone(),
        })
        .collect::<Vec<_>>();

    thread::spawn(move || display_progress(num_items, receiver));

    processes.into_par_iter().for_each(|p| {
        if let Err(err) = process(&p) {
            eprintln!("failed to process an image: {err:?}");
        }
    });

    print!("  Writing HTML pages ...");
    // TODO: make "home" configurable
    let mut breadcrumbs: Vec<String> = vec![String::from("home")];
    write_html(config, &collection, &mut breadcrumbs, &config.toml.output)?;
    println!("\x1B[2K\r\x1B[0;32m✔\x1B[0;m Wrote HTML pages");

    Ok(())
}

fn display_progress(num_items: usize, receiver: mpsc::Receiver<Result<()>>) {
    let spinner = ["⠖", "⠲", "⠴", "⠦"].iter().cycle();

    for (spinner, remaining) in spinner.zip(num_items..0) {
        print!(
            "\x1B[2K\r\x1B[0;36m{spinner}\x1B[0;m Processing {} images ...",
            remaining
        );

        if let Err(err) = io::stdout().flush() {
            eprintln!("failed to flush stdout: {err:?}");
        }

        let Ok(result) = receiver.recv() else {
            eprintln!("failed to receive item");
            continue;
        };

        if let Err(result) = result {
            println!("\x1B[2K\r\x1B[0;31mE\x1B[0;m {}", result);
        }
    }

    println!(
        "\x1B[2K\r\x1B[0;32m✔\x1B[0;m Processed {} images",
        num_items
    );
}

/// Write out HTML for the given `collection` and `breadcrumbs` into `output`.
fn write_html(
    config: &Config,
    collection: &Collection,
    breadcrumbs: &mut Vec<String>,
    output: &Path,
) -> Result<()> {
    if !output.exists() {
        create_dir_all(output)?;
    }

    for child in &collection.collections {
        let subdir = child
            .path
            .file_name()
            .ok_or_else(|| anyhow!("Path ends in .."))?;

        let output = output.join(subdir);

        breadcrumbs.push(subdir.to_string_lossy().to_string());
        write_html(config, child, breadcrumbs, &output)?;
        breadcrumbs.remove(breadcrumbs.len() - 1);
    }

    let mut images = collection
        .items
        .iter()
        .map(|item| Image::new(item, config))
        .collect::<Result<Vec<_>, _>>()?;

    images.sort_by(|a, b| {
        b.date
            .cmp(&a.date)
            .then_with(|| a.thumbnail.cmp(&b.thumbnail))
    });

    let mut children = collection
        .collections
        .iter()
        .map(|collection| Child::from(collection, config))
        .collect::<Result<Vec<_>, _>>()?;

    children.sort_by(|a, b| b.title.cmp(a.title));

    let site = &config.toml.site;
    let is_root = breadcrumbs.len() == 1;
    let page_title = if site.title.is_empty() {
        collection.metadata.title.clone()
    } else if is_root {
        site.title.clone()
    } else {
        format!("{} · {}", collection.metadata.title, site.title)
    };

    let relative_path = output
        .strip_prefix(&config.toml.output)
        .unwrap_or_else(|_| Path::new(""));
    let canonical = canonical_url(&site.url, relative_path);
    let social_path = images
        .first()
        .map(|image| image.thumbnail.clone())
        .or_else(|| children.first().map(|child| child.thumbnail.clone()));
    let social_image = canonical
        .as_ref()
        .and_then(|canonical| social_path.map(|path| format!("{canonical}{path}")));

    let mut context = tera::Context::new();
    let breadcrumbs = breadcrumbs_to_links(breadcrumbs);

    context.insert(
        "collection",
        &Output {
            title: &collection.metadata.title,
            description: &collection.metadata.description,
            breadcrumbs,
            children,
            images,
        },
    );
    context.insert("site", site);
    context.insert("page_title", &page_title);
    context.insert("canonical", &canonical);
    context.insert("social_image", &social_image);

    let static_path = output_path_to_root(output).join("static");
    context.insert("theme_url", &static_path);

    let index_html = output.join("index.html");

    Ok(write(
        index_html,
        config.templates.render("index.html", &context)?,
    )?)
}

fn run_build() -> Result<()> {
    build(&Config::read()?)
}

/// Write out configuration and default theme.
fn run_new() -> Result<()> {
    let paths = [
        "theme/static/css",
        "theme/static/fonts",
        "theme/static/js",
        "theme/templates",
    ];

    for path in paths {
        let path = PathBuf::from(path);

        if !path.exists() {
            create_dir_all(path)?;
        }
    }

    write(config::TOML_FILENAME, include_str!("../example/splat.toml"))?;

    write(
        "theme/templates/index.html",
        include_str!("../example/theme/templates/index.html"),
    )?;

    write(
        "theme/static/css/app.css",
        include_str!("../example/theme/static/css/app.css"),
    )?;

    write(
        "theme/static/favicon.svg",
        include_str!("../example/theme/static/favicon.svg"),
    )?;

    write(
        "theme/static/fonts/barlow-semi-condensed-400.woff2",
        include_bytes!("../example/theme/static/fonts/barlow-semi-condensed-400.woff2"),
    )?;

    write(
        "theme/static/fonts/barlow-semi-condensed-600.woff2",
        include_bytes!("../example/theme/static/fonts/barlow-semi-condensed-600.woff2"),
    )?;

    write(
        "theme/static/fonts/OFL.txt",
        include_str!("../example/theme/static/fonts/OFL.txt"),
    )?;

    write(
        "theme/static/css/photoswipe.css",
        include_str!("../example/theme/static/css/photoswipe.css"),
    )?;

    write(
        "theme/static/js/photoswipe-lightbox.esm.min.js",
        include_str!("../example/theme/static/js/photoswipe-lightbox.esm.min.js"),
    )?;

    write(
        "theme/static/js/photoswipe.esm.min.js",
        include_str!("../example/theme/static/js/photoswipe.esm.min.js"),
    )?;

    println!("\x1B[2K\r\x1B[0;32m✔\x1B[0;m Wrote splat.toml and theme directory");

    Ok(())
}

fn main() {
    let commands = Commands::parse();

    let result = match commands {
        Commands::Build => run_build(),
        Commands::New => run_new(),
    };

    if let Err(err) = result {
        println!("\x1B[2K\r\x1B[0;31mE\x1B[0;m {}", err);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image;
    use metadata::tests::METADATA;
    use std::fs::{copy, create_dir, create_dir_all, write, File};
    use tempfile::{tempdir, TempDir};

    struct Fixture {
        config: Config,
        _dir: TempDir,
    }

    impl Fixture {
        fn collect(&self) -> Result<Option<Collection>> {
            Ok(Collection::new(&self.config.toml.input, &self.config)?)
        }
    }

    fn setup(resize: Option<(u32, u32)>) -> Result<Fixture> {
        setup_with_template(resize, "")
    }

    fn setup_with_template(resize: Option<(u32, u32)>, template: &str) -> Result<Fixture> {
        let dir = tempdir()?;
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        let theme = dir.path().join("theme");
        let template_dir = theme.join("templates");

        create_dir_all(&input)?;
        create_dir_all(&output)?;
        create_dir_all(&template_dir)?;
        write(template_dir.join("index.html"), template)?;

        let config = config::Toml {
            input,
            output,
            theme: config::Theme {
                path: theme,
                process: None,
            },
            thumbnail: config::Thumbnail {
                width: 300,
                height: 200,
                widths: Vec::new(),
                avif: false,
            },
            resize: resize.and_then(|r| {
                Some(config::Resize {
                    width: r.0,
                    height: r.1,
                })
            }),
            site: config::Site::default(),
        };

        Ok(Fixture {
            config: config.try_into()?,
            _dir: dir,
        })
    }

    #[test]
    fn empty_dir_is_none_collection() -> Result<()> {
        let f = setup(None)?;
        let collection = f.collect()?;
        assert!(collection.is_none());
        Ok(())
    }

    #[test]
    fn no_image_is_none_collection() -> Result<()> {
        let f = setup(None)?;
        File::create(f.config.toml.input.join("foo.bar"))?;
        let collection = f.collect()?;
        assert!(collection.is_none());
        Ok(())
    }

    #[test]
    fn single_image_is_some_collection() -> Result<()> {
        let f = setup(None)?;
        File::create(f.config.toml.input.join("test.jpg"))?;
        let collection = f.collect()?;
        assert!(collection.is_some());

        let collection = collection.unwrap();
        assert_eq!(collection.items.len(), 1);
        Ok(())
    }

    #[test]
    fn choose_metadata_thumbnail() -> Result<()> {
        let f = setup(None)?;
        File::create(&f.config.toml.input.join("1.jpg"))?;
        File::create(&f.config.toml.input.join("2.jpg"))?;
        File::create(&f.config.toml.input.join("3.jpg"))?;
        write(f.config.toml.input.join("index.md"), "Thumbnail: 2.jpg")?;

        let collection = f.collect()?.unwrap();
        assert_eq!(collection.thumbnail, f.config.toml.input.join("2.jpg"));
        Ok(())
    }

    #[test]
    fn choose_root_thumbnail() -> Result<()> {
        let f = setup(None)?;
        let image_path = f.config.toml.input.join("test.jpg");
        File::create(&image_path)?;
        write(
            f.config.toml.input.join("index.md"),
            "Thumbnail: doesnotexist.jpg",
        )?;

        let collection = f.collect()?.unwrap();
        assert_eq!(collection.thumbnail, image_path);
        Ok(())
    }

    #[test]
    fn choose_root_thumbnail_on_conflict() -> Result<()> {
        let f = setup(None)?;
        let image_path = f.config.toml.input.join("test.jpg");
        File::create(&image_path)?;
        write(
            f.config.toml.input.join("index.md"),
            "Thumbnail: doesnotexist.jpg",
        )?;

        let collection = f.collect()?.unwrap();
        assert_eq!(collection.thumbnail, image_path);
        Ok(())
    }

    #[test]
    fn choose_subdir_thumbnail() -> Result<()> {
        let f = setup(None)?;
        let subdir = f.config.toml.input.join("a");
        create_dir(&subdir)?;
        let image_path = subdir.join("test.jpg");
        File::create(&image_path)?;

        let collection = f.collect()?.unwrap();
        assert_eq!(collection.thumbnail, image_path);
        Ok(())
    }

    #[test]
    fn single_image_in_subdir() -> Result<()> {
        let f = setup(None)?;
        let subdir = f.config.toml.input.join("a");
        create_dir(&subdir)?;
        File::create(subdir.join("test.jpg"))?;

        let collection = f.collect()?;
        assert!(collection.is_some());

        let collection = collection.unwrap();
        assert_eq!(collection.items.len(), 0);
        assert_eq!(collection.collections.len(), 1);

        let child_collection = &collection.collections[0];
        assert_eq!(child_collection.items.len(), 1);
        assert_eq!(collection.thumbnail, child_collection.thumbnail);
        Ok(())
    }

    #[test]
    fn index_in_root_dir() -> Result<()> {
        let f = setup(None)?;

        File::create(f.config.toml.input.join("test.jpg"))?;

        write(f.config.toml.input.join("index.md"), METADATA)?;
        let collection = f.collect()?;
        assert!(collection.is_some());

        let collection = collection.unwrap();
        assert!(collection.metadata.title == "foo");
        Ok(())
    }

    #[test]
    fn process_copy() -> Result<()> {
        let f = setup(None)?;

        // Copy test.jpg, which is 900x600 pixels to the root input dir.
        copy("data/test.jpg", f.config.toml.input.join("test.jpg"))?;

        build(&f.config)?;
        let copy_name = f.config.toml.output.join("test.jpg");
        let thumb_name = f.config.toml.output.join("thumbnails/test.jpg");

        assert!(copy_name.exists());
        assert!(thumb_name.exists());

        let copy_dims = image::image_dimensions(copy_name)?;
        assert_eq!(copy_dims, (900, 600));

        let thumb_dims = image::image_dimensions(thumb_name)?;
        assert_eq!(thumb_dims, (300, 200));

        Ok(())
    }

    #[test]
    fn process_resize() -> Result<()> {
        let f = setup(Some((600, 400)))?;
        // Copy test.jpg, which is 900x600 pixels to the root input dir.
        copy("data/test.jpg", f.config.toml.input.join("test.jpg"))?;

        build(&f.config)?;
        let copy_name = f.config.toml.output.join("test.jpg");
        let thumb_name = f.config.toml.output.join("thumbnails/test.jpg");

        assert!(copy_name.exists());
        assert!(thumb_name.exists());

        let copy_dims = image::image_dimensions(copy_name)?;
        assert_eq!(copy_dims, (600, 400));

        let thumb_dims = image::image_dimensions(thumb_name)?;
        assert_eq!(thumb_dims, (300, 200));

        Ok(())
    }

    #[test]
    fn escapes_html_and_encodes_urls() -> Result<()> {
        let f = setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        let filename = "test & 'quoted' #1%.jpg";

        copy("data/test.jpg", f.config.toml.input.join(filename))?;
        write(
            f.config.toml.input.join("index.md"),
            "Title: Photos & <stuff>\n\nDescription with *markdown*.",
        )?;

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert!(html.contains("<title>Photos &amp; &lt;stuff&gt;</title>"));
        assert!(html.contains("href=\"test%20%26%20%27quoted%27%20%231%25.jpg\""));
        assert!(html.contains("src=\"thumbnails/test%20%26%20%27quoted%27%20%231%25.jpg\""));
        assert!(html.contains("<em>markdown</em>"));
        Ok(())
    }

    #[test]
    fn preserves_thumbnail_aspect_ratio() -> Result<()> {
        let f = setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        let portrait = image::RgbImage::from_pixel(600, 900, image::Rgb([120, 120, 120]));
        portrait.save(f.config.toml.input.join("portrait.jpg"))?;

        build(&f.config)?;

        let thumbnail = f.config.toml.output.join("thumbnails/portrait.jpg");
        assert_eq!(image::image_dimensions(thumbnail)?, (300, 450));
        Ok(())
    }

    #[test]
    fn writes_site_metadata() -> Result<()> {
        let mut f =
            setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        f.config.toml.site.title = String::from("My gallery");
        f.config.toml.site.description = String::from("Fallback description");
        f.config.toml.site.url = String::from("https://example.com");

        copy("data/test.jpg", f.config.toml.input.join("test.jpg"))?;
        write(
            f.config.toml.input.join("index.md"),
            "Title: Home\n\nWelcome to the gallery.",
        )?;

        let child = f.config.toml.input.join("child");
        create_dir(&child)?;
        copy("data/test.jpg", child.join("child.jpg"))?;
        write(child.join("index.md"), "Title: Child")?;

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert!(html.contains("<title>My gallery</title>"));
        assert!(html.contains("name=\"description\" content=\"Welcome to the gallery.\""));
        assert!(html.contains("rel=\"canonical\" href=\"https://example.com/\""));
        assert!(html
            .contains("property=\"og:image\" content=\"https://example.com/thumbnails/test.jpg\""));
        assert!(html.contains("name=\"twitter:card\" content=\"summary_large_image\""));
        assert!(html.contains("favicon.svg"));
        assert!(html.contains("barlow-semi-condensed-600.woff2"));
        assert!(!html.contains("fonts.googleapis.com"));
        assert!(!html.contains("fonts.gstatic.com"));
        assert!(html.contains("from \"./"));
        assert!(html.contains("/js/photoswipe-lightbox.esm.min.js\""));
        assert!(html.contains("/js/photoswipe.esm.min.js\""));

        let child_html = std::fs::read_to_string(f.config.toml.output.join("child/index.html"))?;
        assert!(child_html.contains("<title>Child · My gallery</title>"));
        assert!(child_html.contains("name=\"description\" content=\"Fallback description\""));
        assert!(child_html.contains("rel=\"canonical\" href=\"https://example.com/child/\""));
        assert!(child_html.contains(
            "property=\"og:image\" content=\"https://example.com/child/thumbnails/child.jpg\""
        ));
        Ok(())
    }

    #[test]
    fn sorts_images_by_capture_date() -> Result<()> {
        let f = setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        copy("data/exif.jpg", f.config.toml.input.join("a-old.jpg"))?;
        copy("data/exif-later.jpg", f.config.toml.input.join("z-new.jpg"))?;

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        let new_index = html
            .find("href=\"z-new.jpg\"")
            .ok_or_else(|| anyhow!("missing newer image"))?;
        let old_index = html
            .find("href=\"a-old.jpg\"")
            .ok_or_else(|| anyhow!("missing older image"))?;
        assert!(new_index < old_index);
        Ok(())
    }

    #[test]
    fn reads_exif_description_and_date() {
        let metadata = read_image_metadata(Path::new("data/exif.jpg"));
        assert_eq!(metadata.description.as_deref(), Some("A test caption"));
        assert_eq!(metadata.date.as_deref(), Some("2024:01:02 03:04:05"));
    }

    #[test]
    fn uses_exif_caption_and_alt() -> Result<()> {
        let f = setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        copy("data/exif.jpg", f.config.toml.input.join("photo.jpg"))?;

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert!(html.contains("alt=\"A test caption\""));
        assert!(html.contains("data-pswp-caption=\"A test caption\""));
        Ok(())
    }

    #[test]
    fn uses_humanized_image_alt() -> Result<()> {
        let f = setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        copy(
            "data/test.jpg",
            f.config.toml.input.join("sunny-beach_01.jpg"),
        )?;

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert!(html.contains("alt=\"Sunny Beach 01\""));
        assert!(!html.contains("alt=\"sunny-beach_01.jpg\""));
        Ok(())
    }

    #[test]
    fn humanizes_filenames() {
        assert_eq!(humanize_filename("sunny-beach_01.jpg"), "Sunny Beach 01");
    }

    #[test]
    fn declares_language_and_heading() -> Result<()> {
        let mut f =
            setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        f.config.toml.site.lang = String::from("de");
        copy("data/test.jpg", f.config.toml.input.join("test.jpg"))?;
        write(
            f.config.toml.input.join("index.md"),
            "Title: Accessible gallery",
        )?;

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert!(html.contains("<html lang=\"de\">"));
        assert!(html.contains("<h1 class=\"visually-hidden\">Accessible gallery</h1>"));
        Ok(())
    }

    #[test]
    fn writes_thumbnail_variants_and_srcset() -> Result<()> {
        let mut f =
            setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;
        f.config.toml.thumbnail.widths = vec![300, 600];
        f.config.toml.thumbnail.avif = true;
        copy("data/test.jpg", f.config.toml.input.join("test.jpg"))?;

        build(&f.config)?;

        let base = f.config.toml.output.join("thumbnails/test.jpg");
        let large = f.config.toml.output.join("thumbnails/600/test.jpg");
        let avif = f.config.toml.output.join("thumbnails/test.avif");
        let large_avif = f.config.toml.output.join("thumbnails/600/test.avif");

        assert_eq!(image::image_dimensions(base)?, (300, 200));
        assert_eq!(image::image_dimensions(large)?, (600, 400));
        assert!(std::fs::metadata(avif)?.len() > 0);
        assert!(std::fs::metadata(large_avif)?.len() > 0);

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert!(html.contains("thumbnails/test.jpg 300w"));
        assert!(html.contains("thumbnails/600/test.jpg 600w"));
        assert!(html.contains("type=\"image/avif\""));
        assert!(html.contains("thumbnails/test.avif 300w"));
        assert!(html.contains("thumbnails/600/test.avif 600w"));
        Ok(())
    }

    #[test]
    fn prioritizes_first_two_images() -> Result<()> {
        let f = setup_with_template(None, include_str!("../example/theme/templates/index.html"))?;

        for name in ["1.jpg", "2.jpg", "3.jpg"] {
            copy("data/test.jpg", f.config.toml.input.join(name))?;
        }

        build(&f.config)?;

        let html = std::fs::read_to_string(f.config.toml.output.join("index.html"))?;
        assert_eq!(html.matches("loading=\"eager\"").count(), 2);
        assert_eq!(html.matches("fetchpriority=\"high\"").count(), 2);
        assert!(html.contains("loading=\"lazy\""));
        Ok(())
    }

    #[test]
    fn breadcrumb_links() -> Result<()> {
        let breadcrumbs = [
            String::from("foo"),
            String::from("bar"),
            String::from("baz"),
        ];
        let links = breadcrumbs_to_links(&breadcrumbs);
        assert_eq!(links[0].title, "foo");
        assert_eq!(links[0].path, "./../..");
        assert_eq!(links[1].title, "bar");
        assert_eq!(links[1].path, "./..");
        assert_eq!(links[2].title, "baz");
        assert_eq!(links[2].path, ".");
        Ok(())
    }
}
