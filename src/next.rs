//! The image that boots next, as staged by `bootc upgrade` or `bootc switch`.
use crate::sandbox::Image;
use crate::util::*;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const COMPOSEFS: &str = "/sysroot/composefs";

/// Written by bootc's two storage backends once an image is ready. `rpm-sysext-prepare.path`
/// watches the same files.
const STAGED: &[&str] = &["/run/composefs/staged-deployment", "/run/ostree/staged-deployment"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NextImage {
    /// An unpacked root directory, which is what ostree deployments are.
    Tree(PathBuf),
    /// The metadata image of a composefs root; file contents are in the repository.
    Composefs(PathBuf),
    /// The one that runs now, but with other files for the platform.
    Booted,
}

pub fn is_staged() -> bool {
    STAGED.iter().any(|p| Path::new(p).exists())
}

impl NextImage {
    pub fn staged() -> Result<Option<Self>> {
        if !is_staged() {
            return Ok(None);
        }
        let text = output(Command::new("bootc").args(["status", "--json", "--format-version=1"]))?;
        Self::from_status(&text)
    }

    fn from_status(text: &str) -> Result<Option<Self>> {
        let status: serde_json::Value = serde_json::from_str(text)?;
        let staged = &status["status"]["staged"];
        if let Some(id) = staged["composefs"]["verity"].as_str() {
            return Ok(Some(Self::Composefs(Path::new(COMPOSEFS).join("images").join(id))));
        }
        let o = &staged["ostree"];
        if let (Some(csum), Some(serial)) = (o["checksum"].as_str(), o["deploySerial"].as_u64()) {
            let stateroot = o["stateroot"].as_str().unwrap_or("default");
            return Ok(Some(Self::Tree(
                format!("/sysroot/ostree/deploy/{stateroot}/deploy/{csum}.{serial}").into(),
            )));
        }
        Ok(None)
    }

    /// Runs `bootc upgrade` and calls `ready` before the new image may boot. If that fails, the
    /// image stays where it is, unused. False if there is no new image.
    pub fn upgrade(ready: impl FnOnce(Self) -> Result<()>) -> Result<bool> {
        let bootc = |args: &[&str]| run(Command::new("bootc").arg("upgrade").args(args));
        let help = output(Command::new("bootc").args(["upgrade", "--help"]))?;
        let hold = help.contains("--download-only") && help.contains("--from-downloaded");
        if !hold {
            eprintln!("warning: this bootc cannot hold an update back until its layer is built");
        }
        bootc(if hold { &["--download-only"] } else { &[] })?;
        let Some(next) = Self::staged()? else { return Ok(false) };
        ready(next).with_context(|| match hold {
            true => {
                "the new image is downloaded, but not used without its layer; try again, or use it \
                 anyway with `bootc upgrade --from-downloaded`"
            }
            false => "the new image has no layer yet",
        })?;
        if hold {
            bootc(&["--from-downloaded"])?;
        }
        Ok(true)
    }

    /// In a private mount namespace, after `reveal_base`.
    pub fn open(&self, work: &Path) -> Result<Image> {
        match self {
            Self::Booted => Image::booted(&work.join("booted")),
            _ => Ok(Image::unpacked(self.mount(work)?)),
        }
    }

    /// Make the root of the image available read-only below `work`. Call this in a private
    /// mount namespace.
    pub fn mount(&self, work: &Path) -> Result<PathBuf> {
        let image = match self {
            Self::Tree(p) => return Ok(p.clone()),
            Self::Composefs(p) => p,
            Self::Booted => return Ok("/".into()),
        };
        let (meta, root) = (work.join("next.meta"), work.join("next"));
        // <repository>/images/<id>
        let repository = image.ancestors().nth(2).context("not in a composefs repository")?;
        fs::create_dir_all(&meta)?;
        fs::create_dir_all(&root)?;
        run(Command::new("mount").args(["-t", "erofs", "-o", "ro,loop"]).arg(image).arg(&meta))
            .context("mounting the metadata of the staged image")?;
        let options = format!(
            "ro,metacopy=on,redirect_dir=on,lowerdir={}::{}/objects",
            meta.display(),
            repository.display()
        );
        run(Command::new("mount").args(["-t", "overlay", "-o", &options, "composefs"]).arg(&root))
            .context("mounting the staged image")?;
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_backends() {
        let cfs = r#"{"status":{"staged":{"ostree":null,"composefs":{"verity":"ab12"}}}}"#;
        assert_eq!(
            NextImage::from_status(cfs).unwrap(),
            Some(NextImage::Composefs("/sysroot/composefs/images/ab12".into()))
        );
        let ostree = r#"{"status":{"staged":{"ostree":
            {"stateroot":"default","checksum":"c0","deploySerial":1}}}}"#;
        assert_eq!(
            NextImage::from_status(ostree).unwrap(),
            Some(NextImage::Tree("/sysroot/ostree/deploy/default/deploy/c0.1".into()))
        );
        assert_eq!(NextImage::from_status(r#"{"status":{"staged":null}}"#).unwrap(), None);
    }
}
