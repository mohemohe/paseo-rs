//! Embeds `crates/desktop/assets/AppIcon.ico` into `paseo-desktop.exe` on Windows MSVC.
#![forbid(unsafe_code)]

use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const ICON_GROUP_ID: u16 = 1;
const LANG_EN_US: u16 = 0x0409;
const MEM_FLAGS_ICON: u16 = 0x1010;
const MEM_FLAGS_GROUP_ICON: u16 = 0x1030;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
    );
    let ico_path = manifest_dir.join("../desktop/assets/AppIcon.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    let ico = std::fs::read(&ico_path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", ico_path.display()));
    let res = ico_to_res(&ico, ICON_GROUP_ID)
        .unwrap_or_else(|error| panic!("invalid {}: {error}", ico_path.display()));

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    let res_path = out_dir.join("app_icon.res");
    std::fs::write(&res_path, res)
        .unwrap_or_else(|error| panic!("failed to write {}: {error}", res_path.display()));
    println!("cargo:rustc-link-arg-bin=paseo-desktop={}", res_path.display());
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| format!("truncated u16 at offset {offset}"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("truncated u32 at offset {offset}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn write_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    data: &[u8],
    memory_flags: u16,
    language_id: u16,
) -> Result<(), String> {
    let data_size = u32::try_from(data.len()).map_err(|_| "resource exceeds u32 length")?;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    Ok(())
}

fn ico_to_res(ico: &[u8], group_id: u16) -> Result<Vec<u8>, String> {
    let reserved = read_u16_le(ico, 0)?;
    let ico_type = read_u16_le(ico, 2)?;
    let count = read_u16_le(ico, 4)?;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err(format!(
            "unexpected ICONDIR header (reserved={reserved}, type={ico_type}, count={count})"
        ));
    }

    let dir_end = 6usize
        .checked_add(usize::from(count) * 16)
        .ok_or_else(|| "ICONDIR size overflow".to_owned())?;
    if dir_end > ico.len() {
        return Err("ICONDIR entries extend past end of file".to_owned());
    }

    let mut out = Vec::with_capacity(ico.len() + 64 + usize::from(count) * 48);
    write_res_entry(&mut out, 0, 0, &[], 0, 0)?;

    let mut group = Vec::with_capacity(6 + usize::from(count) * 14);
    group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group.extend_from_slice(&1u16.to_le_bytes()); // idType (icon)
    group.extend_from_slice(&count.to_le_bytes()); // idCount

    for index in 0..count {
        let entry_offset = 6 + usize::from(index) * 16;
        let entry = &ico[entry_offset..entry_offset + 16];
        let image_size = usize::try_from(read_u32_le(entry, 8)?)
            .map_err(|_| "icon image size does not fit in usize")?;
        let image_offset = usize::try_from(read_u32_le(entry, 12)?)
            .map_err(|_| "icon image offset does not fit in usize")?;
        let image_end = image_offset
            .checked_add(image_size)
            .ok_or_else(|| format!("icon entry {index} offset overflow"))?;
        let image = ico
            .get(image_offset..image_end)
            .ok_or_else(|| format!("icon entry {index} extends past end of file"))?;

        let icon_id = index
            .checked_add(1)
            .ok_or_else(|| "icon resource id overflow".to_owned())?;
        write_res_entry(&mut out, RT_ICON, icon_id, image, MEM_FLAGS_ICON, LANG_EN_US)?;

        // GRPICONDIRENTRY mirrors ICONDIRENTRY except dwImageOffset becomes WORD nId.
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_entry(
        &mut out,
        RT_GROUP_ICON,
        group_id,
        &group,
        MEM_FLAGS_GROUP_ICON,
        LANG_EN_US,
    )?;

    Ok(out)
}
