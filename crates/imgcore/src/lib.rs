//! imgcore: the .cimg container, writer, reader, verifier and restorer.
//! The format is specified in docs/FORMAT.md.

pub mod codec;
pub mod damaged;
pub mod error;
pub mod fatmap;
pub mod format;
pub mod group;
pub mod json;
pub mod layout;
pub mod mem;
pub mod mrimg;
pub mod mrimg_write;
pub mod ntfsmap;
pub mod random;
pub mod reader;
pub mod recover;
pub mod retry;
pub mod sector;
pub mod source;
pub mod spare;
pub mod uncached;
pub mod writer;

pub use codec::Compression;
pub use damaged::{BadSectorSource, Damage, DamageStatus, Phase, SourceGone};
pub use error::{Error, Result};
pub use format::{Extent, ExtentKind};
pub use reader::{
    BlockSink, FileSink, Image, RestoreOptions, RestoreReport, VerifyLevel, VerifyReport,
};
pub use random::ImageReader;
pub use recover::{salvage, SalvageReport};
pub use sector::{verify_written, AlignedBuf, AlignedSink, CompareSink, DeltaDevice, HashLog, RangeSet, ReadBackStats, SectorDevice, TableLast, WriteRec, DELTA_GRANULE};
pub use source::{is_bad_sector, BadSector, BlockSource, FileSource, MemSource};
pub use writer::{create_image, CreateOptions, CreateSummary};
