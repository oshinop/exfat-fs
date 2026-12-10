use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::{
    Label,
    boot_sector::{BootSector, VolumeFlags},
    disk::ReadOffset,
    error::RootError,
    fat::Fat,
};
use bytemuck::from_bytes_mut;
use endify::Endify;
use entry::{
    BitmapEntry, ClusterAllocation, DirEntry, UpcaseTableEntry, VOLUME_GUID_ENTRY_TYPE,
    VolumeGuidEntry, VolumeLabelEntry,
    fs::{FsElement, directory::Directory, file::File},
    parsed::ParsedFileEntry,
};
use reader::{
    DirEntryReader,
    cluster::{ClusterChainOptions, ClusterChainReader},
};

pub mod entry;
pub(crate) mod reader;

/// Buffer used to read the boot sector.
#[repr(align(8))]
struct AlignedBootSector([u8; 512]);

/// Root directory entry.
pub struct RawRoot {
    vol_label: DirEntry,
    vol_guid: DirEntry,
    bitmap: DirEntry,
    uptable: DirEntry,
    items: Vec<DirEntry>,
}

impl RawRoot {
    pub(crate) fn new(
        volume_label: Label,
        volume_guid: Option<u128>,
        bitmap_length_bytes: u64,
        uptable_start_cluster: u32,
    ) -> RawRoot {
        // create volume label entry
        let vol_label = DirEntry::VolumeLabel(VolumeLabelEntry::new(volume_label));

        // create volume GUID entry
        let vol_guid = if let Some(guid) = volume_guid {
            DirEntry::VolumeGuid(VolumeGuidEntry::new(guid))
        } else {
            DirEntry::new_unused(VOLUME_GUID_ENTRY_TYPE)
        };

        // create bitmap entry
        let bitmap = DirEntry::Bitmap(BitmapEntry::new(bitmap_length_bytes));

        // create upcase table entry
        let uptable = DirEntry::UpcaseTable(UpcaseTableEntry::new(uptable_start_cluster));

        RawRoot {
            vol_label,
            vol_guid,
            bitmap,
            uptable,
            items: Vec::default(),
        }
    }

    pub(crate) fn bytes(self) -> Vec<u8> {
        let mut all_items = vec![self.vol_label, self.vol_guid, self.bitmap, self.uptable];
        all_items.extend(self.items);
        all_items
            .into_iter()
            .flat_map(|b| b.bytes())
            .collect::<Vec<u8>>()
    }
}

pub struct Root<O: ReadOffset> {
    volume_label: Option<Label>,
    items: Vec<FsElement<O>>,
}

impl<O: ReadOffset> Root<O> {
    pub fn label(&self) -> Option<&Label> {
        self.volume_label.as_ref()
    }
    pub fn items(&mut self) -> &mut [FsElement<O>] {
        &mut self.items
    }
}

impl<O: ReadOffset> Root<O> {
    pub fn open(device: O) -> Result<Self, RootError<O>> {
        let device = Arc::new(device);
        let mut aligned = Box::new(AlignedBootSector([0u8; 512]));
        device
            .read_exact(0, &mut aligned.0[..])
            .map_err(RootError::Io)?;

        let boot_sector = from_bytes_mut::<BootSector>(&mut aligned.0);

        // convert to native endianess
        let boot_sector = Arc::new(Endify::from_le(*boot_sector));

        // check for fs name
        if boot_sector.filesystem_name != *b"EXFAT   " {
            return Err(RootError::WrongFs);
        }

        // check for bytes per sector shift
        if !(9..=12).contains(&boot_sector.bytes_per_sector_shift) {
            return Err(RootError::InvalidBytesPerSectorShift(
                boot_sector.bytes_per_sector_shift,
            ));
        }

        // check for sectors per cluster shift
        if boot_sector.sectors_per_cluster_shift > 25 - boot_sector.bytes_per_sector_shift {
            return Err(RootError::InvalidSectorsPerClusterShift(
                boot_sector.sectors_per_cluster_shift,
            ));
        }

        // check for number of fats
        let fat_num = if [1, 2].contains(&boot_sector.number_of_fats) {
            Ok(boot_sector.number_of_fats)
        } else {
            Err(RootError::InvalidNumberOfFats(boot_sector.number_of_fats))
        }?;
        let volume_flags = VolumeFlags::from_bits_truncate(boot_sector.volume_flags);

        // check for correct active fat
        if volume_flags.contains(VolumeFlags::ACTIVE_FAT) && fat_num == 1
            || !volume_flags.contains(VolumeFlags::ACTIVE_FAT) && fat_num == 2
        {
            return Err(RootError::InvalidNumberOfFats(fat_num));
        }

        // parse FAT
        let fat = Arc::new(Fat::load(&device, &boot_sector)?);

        let first_cluster = boot_sector.first_cluster_of_root_directory;
        // check for correct index of root cluster
        if first_cluster < 2 || first_cluster > boot_sector.cluster_count + 1 {
            return Err(RootError::InvalidRootDirectoryClusterIndex(first_cluster));
        }

        let mut reader = DirEntryReader::from(ClusterChainReader::try_new(
            Arc::clone(&boot_sector),
            &fat,
            first_cluster,
            ClusterChainOptions::default(),
            Arc::clone(&device),
        )?);

        // Load root directory
        let mut allocation_bitmaps: [Option<BitmapEntry>; 2] = [None, None];
        let mut upcase_table: Option<UpcaseTableEntry> = None;
        let mut volume_label: Option<Label> = None;
        let mut items: Vec<FsElement<O>> = Vec::new();

        while let Some(entry) = reader.read()? {
            // unused entries are ignored
            if entry.unused() {
                continue;
            }

            if !entry.regular() {
                break;
            } else if !entry.primary() {
                return Err(RootError::RootEntryNotPrimary(entry.entry_type()));
            }

            match entry {
                DirEntry::Bitmap(bitmap_entry) => {
                    let index = if allocation_bitmaps[1].is_some() {
                        return Err(RootError::InvalidNumberOfAllocationBitmaps);
                    } else if allocation_bitmaps[0].is_some() {
                        1
                    } else {
                        0
                    };
                    if index != bitmap_entry.index() || !bitmap_entry.valid() {
                        return Err(RootError::InvalidAllocationBitmap);
                    }

                    allocation_bitmaps[index as usize] = Some(bitmap_entry);
                }
                DirEntry::UpcaseTable(upcase_table_entry) => {
                    if upcase_table.is_some() {
                        return Err(RootError::InvalidNumberOfUpcaseTables);
                    }
                    if !upcase_table_entry.valid() {
                        return Err(RootError::InvalidUpcaseTable);
                    }
                    upcase_table = Some(upcase_table_entry);
                }
                DirEntry::VolumeLabel(volume_label_entry) => {
                    if volume_label.is_some() {
                        return Err(RootError::InvalidNumberOfVolumeLabels);
                    }
                    if volume_label_entry.character_count > 11 {
                        return Err(RootError::InvalidVolumeLabel);
                    }

                    volume_label = Some(Label(
                        volume_label_entry.volume_label,
                        volume_label_entry.character_count,
                    ));
                }
                DirEntry::File(file_entry) => {
                    let parsed = ParsedFileEntry::try_new(&file_entry, &mut reader)?;
                    let item = if file_entry.file_attributes.is_directory() {
                        FsElement::D(Directory::new(
                            Arc::clone(&device),
                            Arc::clone(&boot_sector),
                            Arc::clone(&fat),
                            parsed.name,
                            parsed.stream_extension_entry,
                            parsed.timestamps,
                        ))
                    } else {
                        FsElement::F(File::try_new(
                            &device,
                            &boot_sector,
                            &fat,
                            parsed.name,
                            parsed.stream_extension_entry,
                            parsed.timestamps,
                        )?)
                    };

                    items.push(item);
                }
                _ => return Err(RootError::UnexpectedRootEntry(entry.entry_type())),
            }
        }

        // check allocation bitmap count
        if boot_sector.number_of_fats == 2 && allocation_bitmaps[1].is_none()
            || allocation_bitmaps[0].is_none()
        {
            return Err(RootError::InvalidNumberOfAllocationBitmaps);
        }

        // check upcase table
        if upcase_table.is_none() {
            return Err(RootError::InvalidNumberOfUpcaseTables);
        }
        Ok(Root {
            volume_label,
            items,
        })
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::error::{DirectoryError, FileParserError};

    #[derive(Debug)]
    struct MemDisk(Vec<u8>);

    impl ReadOffset for MemDisk {
        type Err = std::io::Error;

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Self::Err> {
            let start = usize::try_from(offset).unwrap_or(self.0.len());
            if start >= self.0.len() {
                return Ok(0);
            }
            let avail = &self.0[start..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            Ok(n)
        }
    }

    const BPS: usize = 512;
    const FAT_SECTOR: usize = 24;
    const HEAP_SECTOR: usize = 25;

    fn cluster_offset(cluster: u32) -> usize {
        (HEAP_SECTOR + (cluster as usize - 2)) * BPS
    }

    fn write_fat_entry(img: &mut [u8], cluster: u32, value: u32) {
        let off = FAT_SECTOR * BPS + (cluster as usize) * 4;
        img[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_slot(img: &mut [u8], cluster: u32, slot: usize, bytes: &[u8; 32]) {
        let off = cluster_offset(cluster) + slot * 32;
        img[off..off + 32].copy_from_slice(bytes);
    }

    fn make_file_set(
        name: &str,
        is_dir: bool,
        first_cluster: u32,
        data_len: u64,
    ) -> [[u8; 32]; 3] {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        assert!(!utf16.is_empty() && utf16.len() <= 15);

        let mut file = [0u8; 32];
        file[0] = 0x85;
        file[1] = 2;
        let attrs: u16 = if is_dir { 0x0010 } else { 0x0020 };
        file[4..6].copy_from_slice(&attrs.to_le_bytes());

        let mut stream = [0u8; 32];
        stream[0] = 0xC0;
        stream[1] = 0x01;
        stream[3] = utf16.len() as u8;
        stream[8..16].copy_from_slice(&data_len.to_le_bytes());
        stream[20..24].copy_from_slice(&first_cluster.to_le_bytes());
        stream[24..32].copy_from_slice(&data_len.to_le_bytes());

        let mut fname = [0u8; 32];
        fname[0] = 0xC1;
        for (i, ch) in utf16.iter().enumerate() {
            fname[2 + i * 2..4 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }

        [file, stream, fname]
    }

    fn make_base_image(cluster_count: u32) -> Vec<u8> {
        let total_sectors = HEAP_SECTOR + cluster_count as usize;
        let mut img = vec![0u8; total_sectors * BPS];

        img[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        img[3..11].copy_from_slice(b"EXFAT   ");
        img[72..80].copy_from_slice(&(total_sectors as u64).to_le_bytes());
        img[80..84].copy_from_slice(&(FAT_SECTOR as u32).to_le_bytes());
        img[84..88].copy_from_slice(&1u32.to_le_bytes());
        img[88..92].copy_from_slice(&(HEAP_SECTOR as u32).to_le_bytes());
        img[92..96].copy_from_slice(&cluster_count.to_le_bytes());
        img[96..100].copy_from_slice(&2u32.to_le_bytes());
        img[108] = 9;
        img[109] = 0;
        img[110] = 1;
        img[510] = 0x55;
        img[511] = 0xAA;

        write_fat_entry(&mut img, 0, 0xFFFFFFF8);
        write_fat_entry(&mut img, 1, 0xFFFFFFFF);
        write_fat_entry(&mut img, 2, 0xFFFFFFFF);
        write_fat_entry(&mut img, 3, 0xFFFFFFFF);
        write_fat_entry(&mut img, 4, 0xFFFFFFFF);

        let mut bitmap = [0u8; 32];
        bitmap[0] = 0x81;
        bitmap[20..24].copy_from_slice(&3u32.to_le_bytes());
        bitmap[24..32].copy_from_slice(&2u64.to_le_bytes());
        write_slot(&mut img, 2, 0, &bitmap);

        let mut upcase = [0u8; 32];
        upcase[0] = 0x82;
        upcase[20..24].copy_from_slice(&4u32.to_le_bytes());
        upcase[24..32].copy_from_slice(&2u64.to_le_bytes());
        write_slot(&mut img, 2, 1, &upcase);

        img
    }

    #[test]
    fn directory_filling_cluster_chain_without_eod_opens_all_entries() {
        let mut img = make_base_image(16);

        write_fat_entry(&mut img, 5, 6);
        write_fat_entry(&mut img, 6, 7);
        write_fat_entry(&mut img, 7, 0xFFFFFFFF);

        for (i, slot) in make_file_set("event", true, 5, (3 * BPS) as u64)
            .iter()
            .enumerate()
        {
            write_slot(&mut img, 2, 2 + i, slot);
        }
        for f in 0..3usize {
            let name = format!("r{f}");
            for (i, slot) in make_file_set(&name, false, 0, 0).iter().enumerate() {
                write_slot(&mut img, 2, 5 + f * 3 + i, slot);
            }
        }
        let mut unused = [0u8; 32];
        unused[0] = 0x05;
        write_slot(&mut img, 2, 14, &unused);
        write_slot(&mut img, 2, 15, &unused);

        let chain = [5u32, 6, 7];
        for idx in 0..16usize {
            let name = format!("f{idx:02}");
            let entries = make_file_set(&name, false, 0, 0);
            for (k, slot) in entries.iter().enumerate() {
                let abs_slot = idx * 3 + k;
                write_slot(&mut img, chain[abs_slot / 16], abs_slot % 16, slot);
            }
        }

        let mut root = Root::open(MemDisk(img)).expect("root open");
        assert_eq!(root.items().len(), 4);

        let event_dir = root
            .items()
            .iter()
            .find_map(|item| match item {
                FsElement::D(d) if d.name() == "event" => Some(d),
                _ => None,
            })
            .expect("event dir");

        let children = event_dir.open().expect("event open");
        let names: Vec<&str> = children
            .iter()
            .map(|el| match el {
                FsElement::F(f) => f.name(),
                FsElement::D(d) => d.name(),
            })
            .collect();
        assert_eq!(names.len(), 16);
        assert_eq!(names[0], "f00");
        assert_eq!(names[15], "f15");
    }

    #[test]
    fn truncated_file_entry_at_end_of_cluster_chain_returns_error() {
        let mut img = make_base_image(16);
        write_fat_entry(&mut img, 5, 0xFFFFFFFF);

        for (i, slot) in make_file_set("broken", true, 5, BPS as u64)
            .iter()
            .enumerate()
        {
            write_slot(&mut img, 2, 2 + i, slot);
        }

        for idx in 0..5usize {
            let name = format!("ok{idx}");
            for (k, slot) in make_file_set(&name, false, 0, 0).iter().enumerate() {
                write_slot(&mut img, 5, idx * 3 + k, slot);
            }
        }
        let mut dangling_file = [0u8; 32];
        dangling_file[0] = 0x85;
        dangling_file[1] = 2;
        write_slot(&mut img, 5, 15, &dangling_file);

        let mut root = Root::open(MemDisk(img)).expect("root open");
        let broken_dir = root
            .items()
            .iter()
            .find_map(|item| match item {
                FsElement::D(d) if d.name() == "broken" => Some(d),
                _ => None,
            })
            .expect("broken dir");

        assert!(matches!(
            broken_dir.open(),
            Err(DirectoryError::InvalidFileEntry(
                FileParserError::NoStreamExtension
            ))
        ));
    }
}
