use crate::config;
use crate::Item;
use anyhow::{anyhow, Context, Result};
use image::{imageops, ImageEncoder, ImageReader};
use std::fs::{copy, create_dir_all, File};
use std::path::Path;
use std::sync::mpsc::Sender;

pub struct Process<'a> {
    pub config: &'a config::Config,
    pub item: &'a Item,
    pub sender: Sender<Result<()>>,
}

fn resize(source: &Path, dest: &Path, width: u32, height: u32) -> Result<()> {
    let image = ImageReader::open(source)?
        .decode()
        .context(format!("{:?} does not seem to be a valid image", source))?;
    let resized = image.resize_to_fill(width, height, imageops::FilterType::Lanczos3);

    if dest
        .extension()
        .is_some_and(|extension| extension == "avif")
    {
        let file = File::create(dest)?;
        let encoder = image::codecs::avif::AvifEncoder::new_with_speed_quality(file, 8, 80);
        encoder.write_image(
            resized.as_bytes(),
            resized.width(),
            resized.height(),
            resized.color().into(),
        )?;
    } else {
        resized.save(dest)?;
    }

    Ok(())
}

pub fn is_older(first: &Path, second: &Path) -> Result<bool> {
    Ok(first.metadata()?.modified()? < second.metadata()?.modified()?)
}

fn generate_thumbnail(p: &Process) -> Result<()> {
    let variants = p
        .item
        .thumbnail_variants(p.config)
        .into_iter()
        .chain(p.item.avif_thumbnail_variants(p.config));

    for (width, height, thumbnail) in variants {
        if let Some(dir) = thumbnail.parent() {
            if !dir.exists() {
                create_dir_all(dir)?;
            }
        }

        if !thumbnail.exists() || is_older(&thumbnail, &p.item.from)? {
            resize(&p.item.from, &thumbnail, width, height)?;
        }
    }

    Ok(())
}

fn wrapped_process(p: &Process) -> Result<()> {
    generate_thumbnail(p)?;

    if p.item.to.exists() && is_older(&p.item.to, &p.item.from)? {
        return Ok(());
    }

    match &p.config.toml.resize {
        Some(target) => resize(&p.item.from, &p.item.to, target.width, target.height),
        None => copy(&p.item.from, &p.item.to)
            .context(format!("Copying {:?} => {:?}", p.item.from, p.item.to))
            .map(|_| ()),
    }?;

    Ok(())
}

pub fn process(p: &Process) -> Result<()> {
    p.sender.send(wrapped_process(p))?;
    Ok(())
}

fn do_copy(path: &Path, prefix: &Path, output: &Path) -> Result<()> {
    for item in path.read_dir()? {
        let path = item?.path();
        let dest = output.join(path.strip_prefix(prefix)?);

        if path.is_dir() {
            create_dir_all(dest)?;
            do_copy(&path, prefix, output)?;
        } else if !dest.exists() || is_older(&dest, &path)? {
            copy(&path, dest)?;
        }
    }

    Ok(())
}

pub fn copy_recursively(path: &Path, output: &Path) -> Result<()> {
    let prefix = path.parent().ok_or_else(|| anyhow!("No parent"))?;
    do_copy(path, prefix, output)
}
