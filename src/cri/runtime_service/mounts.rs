use super::{cri_propagation_to_oci, oci_propagation_to_cri};
use crate::proto::runtime::v1::{ImageSpec, Mount};
use crate::sandbox::{ImageVolume, VolumeMount};
use crate::storage::ImageManager;
use std::path::{Component, Path};
use tonic::Status;

pub(super) async fn from_cri(
    mount: Mount,
    handler: &str,
    images: &ImageManager,
    recursive_supported: bool,
    idmap: Option<crate::core::config::IdRange>,
) -> Result<VolumeMount, Status> {
    if let Some(ids) = idmap {
        if mount.uid_mappings != [super::mapping(ids)]
            || mount.gid_mappings != mount.uid_mappings
            || mount.propagation != 0
            || mount.image.is_some()
            || !Path::new(&mount.host_path).is_absolute()
            || !mount.mount_options.is_empty()
            || mount.selinux_relabel
        {
            return Err(Status::invalid_argument(
                "mapped Pod requires private host mounts with matching UID and GID maps",
            ));
        }
    } else if !mount.uid_mappings.is_empty() || !mount.gid_mappings.is_empty() {
        return Err(Status::unimplemented("idmapped mounts are unavailable"));
    }
    if mount.recursive_read_only {
        if !mount.readonly || mount.propagation != 0 {
            return Err(Status::invalid_argument(
                "recursive read-only requires a read-only mount and private propagation",
            ));
        }
        if !recursive_supported && mount.image.is_none() {
            return Err(Status::unimplemented(
                "recursive read-only mounts are unavailable",
            ));
        }
    }
    let image = if let Some(spec) = mount.image {
        if handler != "runc" {
            return Err(Status::unimplemented(
                "image volumes require the native OCI backend",
            ));
        }
        if !mount.readonly || !mount.host_path.is_empty() {
            return Err(Status::invalid_argument(
                "image volumes require readonly and an empty host_path",
            ));
        }
        if spec.image.is_empty() || !matches!(spec.runtime_handler.as_str(), "" | "runc") {
            return Err(Status::invalid_argument(
                "expected a pulled native volume image",
            ));
        }
        let dst = Path::new(&mount.container_path);
        let sub = Path::new(&mount.image_sub_path);
        if !dst.is_absolute()
            || dst == Path::new("/")
            || sub.is_absolute()
            || dst
                .components()
                .chain(sub.components())
                .any(|c| c == Component::ParentDir)
            || mount.container_path.contains('\0')
            || mount.image_sub_path.contains('\0')
        {
            return Err(Status::invalid_argument(
                "invalid image volume destination or subPath",
            ));
        }
        if mount.propagation != 0
            || mount.selinux_relabel
            || mount
                .mount_options
                .iter()
                .any(|o| !matches!(o.as_str(), "ro" | "nodev" | "nosuid" | "noexec"))
        {
            return Err(Status::invalid_argument(
                "unsupported image volume mount options",
            ));
        }
        let (image_id, manifest) = images.volume_reference(&spec.image).await?;
        Some(ImageVolume {
            requested: spec.image,
            user_specified_image: spec.user_specified_image,
            runtime_handler: spec.runtime_handler,
            annotations: spec.annotations,
            image_id,
            manifest,
            sub_path: mount.image_sub_path,
            options: mount.mount_options,
        })
    } else {
        if !mount.image_sub_path.is_empty() {
            return Err(Status::invalid_argument(
                "image_sub_path requires an image volume",
            ));
        }
        None
    };
    Ok(VolumeMount {
        idmap,
        host_path: mount.host_path.into(),
        container_path: mount.container_path,
        readonly: mount.readonly,
        recursive_read_only: mount.recursive_read_only,
        propagation: cri_propagation_to_oci(mount.propagation),
        image,
    })
}

pub(super) fn status(volume: &VolumeMount) -> Mount {
    let mut mount = Mount {
        container_path: volume.container_path.clone(),
        readonly: volume.readonly,
        recursive_read_only: volume.recursive_read_only,
        propagation: oci_propagation_to_cri(&volume.propagation),
        ..Default::default()
    };
    if let Some(ids) = volume.idmap {
        mount.uid_mappings.push(super::mapping(ids));
        mount.gid_mappings.push(super::mapping(ids));
    }
    if let Some(image) = &volume.image {
        mount.image = Some(ImageSpec {
            image: image.requested.clone(),
            annotations: image.annotations.clone(),
            user_specified_image: image.user_specified_image.clone(),
            runtime_handler: image.runtime_handler.clone(),
            image_ref: image.image_id.clone(),
        });
        mount.image_sub_path.clone_from(&image.sub_path);
        mount.mount_options.clone_from(&image.options);
    } else {
        mount.host_path = volume.host_path.to_string_lossy().into_owned();
    }
    mount
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_host_mount_records_keep_their_source_and_propagation() {
        let volume: VolumeMount = serde_json::from_str(
            r#"{"host_path":"/host","container_path":"/data","readonly":true,"propagation":"rslave"}"#,
        ).unwrap();
        let mount = status(&volume);
        assert_eq!(mount.host_path, "/host");
        assert_eq!(mount.container_path, "/data");
        assert_eq!(mount.propagation, 1);
        assert!(mount.readonly && !mount.recursive_read_only && mount.image.is_none());
    }
}
