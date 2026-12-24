//! Извлечение файлов из образов.

use crate::error::{MagicError, Result};
use crate::formats::{detect_format, ImageFormat};
use std::fs;
use std::path::Path;

pub fn extract_image(image: &Path, output: &Path) -> Result<()> {
    let format = detect_format(image)?;
    fs::create_dir_all(output)?;

    match format {
        ImageFormat::Sparse => extract_sparse(image, output),
        ImageFormat::Ext4 => extract_ext4(image, output),
        ImageFormat::Erofs => extract_erofs(image, output),
        ImageFormat::Arcs => crate::formats::arcs::extract(image, output),
        ImageFormat::Raw => {
            // Сырая копия — промежуточная распаковка, а не часть раздела:
            // в папке раздела ей не место, оттуда её заберёт упаковка.
            let scratch = tempfile::Builder::new()
                .prefix("magickitchen-unpack-")
                .tempdir()?;
            crate::cancel::copy_file(image, &scratch.path().join("raw.img"))?;
            Ok(())
        }
        ImageFormat::Payload => Err(MagicError::UnsupportedFormat(
            "Use extract_payload to unpack payload.bin partitions".into(),
        )),
        ImageFormat::Super => Err(MagicError::UnsupportedFormat(
            "Use extract_super_partitions to unpack Super partitions".into(),
        )),
        _ => Err(MagicError::UnsupportedFormat(format.name().into())),
    }
}

fn extract_sparse(image: &Path, output: &Path) -> Result<()> {
    use crate::formats::sparse::SparseImage;

    let sparse = SparseImage::from_file(image)?;
    // Сырой образ держим во временной папке: лежащий в разделе `raw.img`
    // упаковщик потом затащит в новый образ.
    let scratch = tempfile::Builder::new()
        .prefix("magickitchen-unpack-")
        .tempdir_in(output.parent().unwrap_or(Path::new(".")))?;
    let raw_path = scratch.path().join("raw.img");

    let mut raw_file = fs::File::create(&raw_path)?;
    sparse.unpack(&mut raw_file)?;
    drop(raw_file);

    // Контексты называются по исходному образу, а не по временному raw.img.
    super::ext4_extract::extract_named(&raw_path, output, image)
}

fn extract_ext4(image: &Path, output: &Path) -> Result<()> {
    super::ext4_extract::extract(image, output)
}

fn extract_erofs(image: &Path, output: &Path) -> Result<()> {
    // erofsfuse — только Linux и требует FUSE + root. На других платформах
    // образ читается собственным ридером, без внешних зависимостей.
    if cfg!(unix) {
        let mut help = std::process::Command::new("erofsfuse");
        help.arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let has_fuse = match crate::cancel::run_captured(&mut help, MagicError::from) {
            Ok(_) => true,
            Err(MagicError::Cancelled(_)) => return Err(crate::cancel::cancelled()),
            Err(_) => false,
        };

        if has_fuse {
            let mut mount = std::process::Command::new("erofsfuse");
            mount.arg(image).arg(output);
            let out = crate::cancel::run_captured(&mut mount, MagicError::from)?;
            if crate::cancel::is_cancelled() {
                return Err(crate::cancel::cancelled());
            }
            if out.status.success() {
                // erofsfuse только монтирует образ (read-only), поэтому
                // fs_config/file_contexts кладём рядом с точкой монтирования.
                let dir = output.parent().unwrap_or(output);
                if let Err(e) = super::erofs_extract::extract_metadata_only(image, dir) {
                    if crate::cancel::is_cancelled() {
                        return Err(crate::cancel::cancelled());
                    }
                    tracing::warn!("erofs: fs_config/file_contexts not written: {}", e);
                }
                return Ok(());
            }
        }
    }

    super::erofs_extract::extract(image, output)
}
