//! MBR + FAT32 formatter for the microSD card.
//!
//! Writes a single-partition Master Boot Record (MBR) at LBA 0 (partition 1 starting at
//! [`PARTITION_START_LBA`] = 2048 for 1 MiB alignment, type `0x0C` FAT32 LBA), followed by the
//! FAT32 boot sector (with its backup), FSInfo sector, both FAT copies, and an empty root
//! directory cluster. Using an MBR partition table is required by `embedded-sdmmc` and matches
//! standard SD cards formatted on Windows, macOS, and Linux.
//!
//! The volume is written sector by sector through [`SectorWriter`], so the same code runs on the
//! device over SPI and on the host in tests.
//!
//! Formatting is destructive. Callers must confirm with the user before calling it.

use alloc::vec::Vec;

/// Bytes per sector. FAT32 on SD cards always uses 512-byte sectors here.
pub const SECTOR: usize = 512;
/// First sector of partition 1 (1 MiB alignment, standard for SDHC/SDXC cards).
pub const PARTITION_START_LBA: u32 = 2048;
/// MBR partition type for FAT32 with LBA addressing.
const PARTITION_TYPE_FAT32_LBA: u8 = 0x0C;
/// Reserved sectors before the first FAT (Microsoft recommends 32 for FAT32).
const RESERVED_SECTORS: u32 = 32;
/// Two FAT copies, as every FAT volume has.
const NUM_FATS: u32 = 2;
/// Sector of the FSInfo structure, and of its backup copy (boot sector + 6).
const FSINFO_SECTOR: u32 = 1;
const BACKUP_BOOT_SECTOR: u32 = 6;
/// Root directory is the first data cluster.
const ROOT_CLUSTER: u32 = 2;
/// A FAT32 volume needs at least this many clusters, or it would be read as FAT16.
const MIN_FAT32_CLUSTERS: u32 = 65_525;

/// Destination for sector writes (the SD card, or an in-memory image in tests).
pub trait SectorWriter {
    type Error;

    /// Writes one 512-byte sector at absolute logical block address `lba`.
    fn write_sector(&mut self, lba: u32, sector: &[u8; SECTOR]) -> Result<(), Self::Error>;

    /// Writes `count` zeroed sectors starting at `lba`. Devices that support multi-block writes
    /// should override this, since clearing a FAT touches tens of thousands of sectors.
    fn write_zeros(&mut self, lba: u32, count: u32) -> Result<(), Self::Error> {
        let zero = [0u8; SECTOR];
        for s in 0..count {
            self.write_sector(lba + s, &zero)?;
        }
        Ok(())
    }
}

/// Why a volume could not be formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatError<E> {
    /// The card is too small to be a valid FAT32 volume (under about 32 MB).
    TooSmall { sectors: u32 },
    /// The writer reported an error while writing a sector.
    Write(E),
}

/// Parameters derived from the card size, exposed so the UI and tests can report them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub total_sectors: u32,
    pub sectors_per_cluster: u32,
    pub sectors_per_fat: u32,
    pub data_start: u32,
    pub cluster_count: u32,
}

/// Picks the cluster size the way SD Association and `mkfs.vfat` do for FAT32.
fn sectors_per_cluster_for(total_sectors: u32) -> u32 {
    let mib = (u64::from(total_sectors) * SECTOR as u64) / (1024 * 1024);
    if mib <= 8 * 1024 {
        8 // 4 KiB
    } else if mib <= 16 * 1024 {
        16 // 8 KiB
    } else if mib <= 32 * 1024 {
        32 // 16 KiB
    } else {
        64 // 32 KiB
    }
}

/// Computes the FAT size and data layout for a card of `total_sectors` sectors.
///
/// Starts from the size-based cluster choice and halves it while the card would have fewer
/// than [`MIN_FAT32_CLUSTERS`] clusters (small cards would otherwise be read as FAT16).
/// Returns `None` when the card is too small for FAT32 even with 512-byte clusters.
pub fn layout_for(total_sectors: u32) -> Option<Layout> {
    let mut spc = sectors_per_cluster_for(total_sectors);
    loop {
        if let Some(layout) = layout_with_cluster(total_sectors, spc) {
            return Some(layout);
        }
        if spc == 1 {
            return None;
        }
        spc /= 2;
    }
}

/// Layout for a fixed cluster size, or `None` if it does not yield enough FAT32 clusters.
fn layout_with_cluster(total_sectors: u32, spc: u32) -> Option<Layout> {
    // Fixed point: the FAT must hold one 32-bit entry per cluster, and the cluster count
    // depends on how many sectors the two FATs take.
    let mut fat_sectors = 1u32;
    loop {
        let overhead = RESERVED_SECTORS + NUM_FATS * fat_sectors;
        if total_sectors <= overhead {
            return None;
        }
        let clusters = (total_sectors - overhead) / spc;
        let needed = ((clusters + 2) * 4).div_ceil(SECTOR as u32);
        if needed <= fat_sectors {
            if clusters < MIN_FAT32_CLUSTERS {
                return None;
            }
            return Some(Layout {
                total_sectors,
                sectors_per_cluster: spc,
                sectors_per_fat: fat_sectors,
                data_start: RESERVED_SECTORS + NUM_FATS * fat_sectors,
                cluster_count: clusters,
            });
        }
        fat_sectors = needed;
    }
}

/// Formats a card of `total_sectors` sectors with an MBR partition table at LBA 0 and an empty
/// FAT32 volume starting at [`PARTITION_START_LBA`], labelled `label` (up to 11 characters,
/// padded with spaces). `serial` is the volume serial number.
pub fn format_fat32<W: SectorWriter>(
    writer: &mut W,
    total_sectors: u32,
    label: &str,
    serial: u32,
) -> Result<Layout, FormatError<W::Error>> {
    let part_sectors = total_sectors
        .checked_sub(PARTITION_START_LBA)
        .ok_or(FormatError::TooSmall {
            sectors: total_sectors,
        })?;
    let layout = layout_for(part_sectors).ok_or(FormatError::TooSmall {
        sectors: total_sectors,
    })?;

    // LBA 0: MBR with one FAT32 LBA partition starting at PARTITION_START_LBA.
    let mbr = mbr_sector(PARTITION_START_LBA, part_sectors);
    write(writer, 0, &mbr)?;

    let base = PARTITION_START_LBA;
    let boot = boot_sector(&layout, label, serial);
    let fsinfo = fsinfo_sector(layout.cluster_count - 1);
    write(writer, base, &boot)?;
    write(writer, base + FSINFO_SECTOR, &fsinfo)?;
    write(writer, base + BACKUP_BOOT_SECTOR, &boot)?;
    write(writer, base + BACKUP_BOOT_SECTOR + FSINFO_SECTOR, &fsinfo)?;

    // Both FATs: first sector holds the reserved entries, the rest are free (zero).
    let zero = [0u8; SECTOR];
    let mut fat_head = zero;
    fat_head[0..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes()); // media descriptor
    fat_head[4..8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes()); // clean-shutdown bits
    fat_head[8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes()); // root directory: end of chain
    for copy in 0..NUM_FATS {
        let fat_lba = base + RESERVED_SECTORS + copy * layout.sectors_per_fat;
        write(writer, fat_lba, &fat_head)?;
        zeros(writer, fat_lba + 1, layout.sectors_per_fat - 1)?;
    }

    // Root directory: clear its cluster, then add the volume-label entry in its first sector.
    let root_lba = base + layout.data_start;
    let mut label_sector = zero;
    label_sector[0..11].copy_from_slice(&padded_label(label));
    label_sector[11] = 0x08; // volume label attribute
    write(writer, root_lba, &label_sector)?;
    zeros(writer, root_lba + 1, layout.sectors_per_cluster - 1)?;

    Ok(layout)
}

fn write<W: SectorWriter>(
    writer: &mut W,
    lba: u32,
    sector: &[u8; SECTOR],
) -> Result<(), FormatError<W::Error>> {
    writer.write_sector(lba, sector).map_err(FormatError::Write)
}

fn zeros<W: SectorWriter>(writer: &mut W, lba: u32, count: u32) -> Result<(), FormatError<W::Error>> {
    if count == 0 {
        return Ok(());
    }
    writer.write_zeros(lba, count).map_err(FormatError::Write)
}

fn padded_label(label: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    for (dst, src) in out.iter_mut().zip(label.bytes()) {
        *dst = if src.is_ascii_lowercase() {
            src.to_ascii_uppercase()
        } else {
            src
        };
    }
    out
}

fn mbr_sector(lba_start: u32, num_sectors: u32) -> [u8; SECTOR] {
    let mut s = [0u8; SECTOR];
    // Partition 1 entry at byte 446 (16 bytes).
    let p = &mut s[446..462];
    p[0] = 0x00; // non-bootable
    p[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS start (LBA-addressed)
    p[4] = PARTITION_TYPE_FAT32_LBA;
    p[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS end (LBA-addressed)
    p[8..12].copy_from_slice(&lba_start.to_le_bytes());
    p[12..16].copy_from_slice(&num_sectors.to_le_bytes());
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

fn boot_sector(layout: &Layout, label: &str, serial: u32) -> [u8; SECTOR] {
    let mut s = [0u8; SECTOR];
    s[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]); // jump over the BPB
    s[3..11].copy_from_slice(b"MSWIN4.1");
    s[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes()); // bytes per sector
    s[13] = layout.sectors_per_cluster as u8;
    s[14..16].copy_from_slice(&(RESERVED_SECTORS as u16).to_le_bytes());
    s[16] = NUM_FATS as u8;
    // 17..19 root entries (0 for FAT32), 19..21 total16 (0), 22..24 fat16 size (0)
    s[21] = 0xF8; // fixed media
    s[24..26].copy_from_slice(&63u16.to_le_bytes()); // sectors per track
    s[26..28].copy_from_slice(&255u16.to_le_bytes()); // heads
    s[28..32].copy_from_slice(&PARTITION_START_LBA.to_le_bytes()); // hidden sectors
    s[32..36].copy_from_slice(&layout.total_sectors.to_le_bytes());
    s[36..40].copy_from_slice(&layout.sectors_per_fat.to_le_bytes());
    // 40..42 ext flags, 42..44 fs version (0)
    s[44..48].copy_from_slice(&ROOT_CLUSTER.to_le_bytes());
    s[48..50].copy_from_slice(&(FSINFO_SECTOR as u16).to_le_bytes());
    s[50..52].copy_from_slice(&(BACKUP_BOOT_SECTOR as u16).to_le_bytes());
    s[64] = 0x80; // drive number
    s[66] = 0x29; // extended boot signature
    s[67..71].copy_from_slice(&serial.to_le_bytes());
    s[71..82].copy_from_slice(&padded_label(label));
    s[82..90].copy_from_slice(b"FAT32   ");
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

/// FSInfo sector. `free_clusters` is the count after formatting (the root uses one cluster).
fn fsinfo_sector(free_clusters: u32) -> [u8; SECTOR] {
    let mut s = [0u8; SECTOR];
    s[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes()); // "RRaA"
    s[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes()); // "rrAa"
    s[488..492].copy_from_slice(&free_clusters.to_le_bytes());
    s[492..496].copy_from_slice(&3u32.to_le_bytes()); // first cluster after the root
    s[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    s
}

/// Sector writer that collects an image in memory (used by tests and host tooling).
pub struct VecImage {
    pub sectors: Vec<[u8; SECTOR]>,
}

impl VecImage {
    pub fn new(total_sectors: u32) -> Self {
        Self {
            sectors: alloc::vec![[0u8; SECTOR]; total_sectors as usize],
        }
    }
}

impl SectorWriter for VecImage {
    type Error = ();

    fn write_sector(&mut self, lba: u32, sector: &[u8; SECTOR]) -> Result<(), ()> {
        let slot = self.sectors.get_mut(lba as usize).ok_or(())?;
        *slot = *sector;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 64 MiB card: 131072 sectors, which is big enough for FAT32 with 4 KiB clusters.
    const SECTORS_64M: u32 = 131_072;

    fn u32_at(s: &[u8; SECTOR], off: usize) -> u32 {
        u32::from_le_bytes([s[off], s[off + 1], s[off + 2], s[off + 3]])
    }

    #[test]
    fn too_small_cards_are_refused() {
        assert_eq!(layout_for(1024), None);
        let mut img = VecImage::new(1024);
        assert_eq!(
            format_fat32(&mut img, 1024, "METIS", 1),
            Err(FormatError::TooSmall { sectors: 1024 })
        );
    }

    #[test]
    fn cluster_size_follows_card_size() {
        assert_eq!(sectors_per_cluster_for(SECTORS_64M), 8); // 64 MiB -> 4 KiB
        assert_eq!(sectors_per_cluster_for(16 * 1024 * 2048), 16); // 16 GiB -> 8 KiB
        assert_eq!(sectors_per_cluster_for(32 * 1024 * 2048), 32); // 32 GiB -> 16 KiB
        assert_eq!(sectors_per_cluster_for(64 * 1024 * 2048), 64); // 64 GiB -> 32 KiB
    }

    #[test]
    fn layout_fits_the_card_exactly() {
        let l = layout_for(SECTORS_64M).expect("64 MiB is FAT32-capable");
        let fats = NUM_FATS * l.sectors_per_fat;
        assert_eq!(l.data_start, RESERVED_SECTORS + fats);
        assert!(l.data_start + l.cluster_count * l.sectors_per_cluster <= l.total_sectors);
        // Every cluster needs a 4-byte FAT entry, plus the two reserved entries.
        assert!((l.cluster_count + 2) * 4 <= l.sectors_per_fat * SECTOR as u32);
    }

    #[test]
    fn mbr_and_boot_sector_describe_a_fat32_volume() {
        let mut img = VecImage::new(SECTORS_64M);
        let l = format_fat32(&mut img, SECTORS_64M, "metis", 0xDEAD_BEEF).expect("formats");

        // LBA 0: MBR partition 1
        let mbr = &img.sectors[0];
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);
        assert_eq!(mbr[446] & 0x7F, 0x00, "valid MBR partition status");
        assert_eq!(mbr[446 + 4], PARTITION_TYPE_FAT32_LBA);
        assert_eq!(u32_at(mbr, 446 + 8), PARTITION_START_LBA);
        assert_eq!(u32_at(mbr, 446 + 12), SECTORS_64M - PARTITION_START_LBA);

        // LBA PARTITION_START_LBA: FAT32 boot sector
        let boot = &img.sectors[PARTITION_START_LBA as usize];
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);
        assert_eq!(u16::from_le_bytes([boot[11], boot[12]]), 512);
        assert_eq!(boot[13] as u32, l.sectors_per_cluster);
        assert_eq!(u16::from_le_bytes([boot[14], boot[15]]) as u32, RESERVED_SECTORS);
        assert_eq!(boot[16] as u32, NUM_FATS);
        assert_eq!(u16::from_le_bytes([boot[17], boot[18]]), 0, "FAT32 has no root entries");
        assert_eq!(u32_at(boot, 28), PARTITION_START_LBA);
        assert_eq!(u32_at(boot, 32), SECTORS_64M - PARTITION_START_LBA);
        assert_eq!(u32_at(boot, 36), l.sectors_per_fat);
        assert_eq!(u32_at(boot, 44), ROOT_CLUSTER);
        assert_eq!(&boot[82..90], b"FAT32   ");
        assert_eq!(&boot[71..82], b"METIS      ", "label is upper-cased and space padded");
        assert_eq!(u32_at(boot, 67), 0xDEAD_BEEF);
    }

    #[test]
    fn backup_boot_sector_matches_the_primary() {
        let mut img = VecImage::new(SECTORS_64M);
        format_fat32(&mut img, SECTORS_64M, "METIS", 7).expect("formats");
        let base = PARTITION_START_LBA as usize;
        assert_eq!(img.sectors[base], img.sectors[base + BACKUP_BOOT_SECTOR as usize]);
        assert_eq!(
            img.sectors[base + 1],
            img.sectors[base + (BACKUP_BOOT_SECTOR + FSINFO_SECTOR) as usize]
        );
    }

    #[test]
    fn fat_starts_with_reserved_entries_in_both_copies() {
        let mut img = VecImage::new(SECTORS_64M);
        let l = format_fat32(&mut img, SECTORS_64M, "METIS", 7).expect("formats");
        for copy in 0..NUM_FATS {
            let base = (PARTITION_START_LBA + RESERVED_SECTORS + copy * l.sectors_per_fat) as usize;
            let fat = &img.sectors[base];
            assert_eq!(u32_at(fat, 0), 0x0FFF_FFF8);
            assert_eq!(u32_at(fat, 4), 0x0FFF_FFFF);
            assert_eq!(u32_at(fat, 8), 0x0FFF_FFFF, "root directory is a single-cluster chain");
            assert_eq!(u32_at(fat, 12), 0, "cluster 3 is free");
        }
    }

    #[test]
    fn root_directory_carries_the_volume_label() {
        let mut img = VecImage::new(SECTORS_64M);
        let l = format_fat32(&mut img, SECTORS_64M, "METIS", 7).expect("formats");
        let root = &img.sectors[(PARTITION_START_LBA + l.data_start) as usize];
        assert_eq!(&root[0..11], b"METIS      ");
        assert_eq!(root[11], 0x08);
    }

    /// Writes a 64 MiB image for `fsck.vfat` (run with `--ignored`, then `fsck.vfat -n` it).
    #[test]
    #[ignore]
    fn dump_image_for_fsck() {
        extern crate std;
        let mut img = VecImage::new(SECTORS_64M);
        format_fat32(&mut img, SECTORS_64M, "METIS", 0x1234_5678).expect("formats");
        let bytes: Vec<u8> = img.sectors.iter().flat_map(|s| s.iter().copied()).collect();
        std::fs::write("/tmp/metis_fat32.img", bytes).expect("write image");
    }

    #[test]
    fn writer_errors_are_reported() {
        struct Broken;
        impl SectorWriter for Broken {
            type Error = u8;
            fn write_sector(&mut self, lba: u32, _: &[u8; SECTOR]) -> Result<(), u8> {
                if lba == PARTITION_START_LBA + RESERVED_SECTORS { Err(5) } else { Ok(()) }
            }
        }
        assert_eq!(
            format_fat32(&mut Broken, SECTORS_64M, "METIS", 1),
            Err(FormatError::Write(5))
        );
    }
}
