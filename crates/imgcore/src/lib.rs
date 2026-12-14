//! imgcore: the .cimg container, writer, reader, verifier and restorer.
//! The format is specified in docs/FORMAT.md.

pub mod codec;
pub mod error;
pub mod format;
pub mod json;
pub mod layout;
pub mod mrimg;
pub mod mrimg_write;
pub mod reader;
pub mod retry;
pub mod sector;
pub mod source;
pub mod uncached;
pub mod writer;

pub use codec::Compression;
pub use error::{Error, Result};
pub use format::{Extent, ExtentKind};
pub use reader::{
    salvage, BlockSink, FileSink, Image, RestoreOptions, RestoreReport, SalvageReport, VerifyLevel,
    VerifyReport,
};
pub use sector::{verify_written, AlignedBuf, AlignedSink, CompareSink, DeltaDevice, HashLog, RangeSet, ReadBackStats, SectorDevice, WriteRec, DELTA_GRANULE};
pub use source::{BlockSource, FileSource, MemSource};
pub use writer::{create_image, CreateOptions, CreateSummary};
