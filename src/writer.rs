use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, prelude::*},
    marker::PhantomData,
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayBuilder, AsArray, RecordBatch},
    datatypes::{Field, FieldRef, Schema},
};
use mzpeaks::{CentroidPeak, DeconvolutedPeak};
use parquet::{
    arrow::{ArrowWriter, arrow_writer::ArrowWriterOptions},
    basic::Compression,
    encryption::encrypt::FileEncryptionProperties,
    file::{metadata::KeyValue, properties::DEFAULT_MAX_ROW_GROUP_SIZE},
};

use mzdata::{
    io::{RandomAccessSpectrumSource, StreamingSpectrumIterator},
    meta::{FileMetadataConfig, MSDataFileMetadata},
    params::ControlledVocabulary,
    prelude::*,
    spectrum::{ArrayType, BinaryArrayMap, Chromatogram, MultiLayerSpectrum, SignalContinuity},
};

use crate::{
    BufferName,
    archive::{DataKind, EntityType, FileEntry, MzPeakArchiveType, ZipArchiveWriter},
    buffer_descriptors::BufferOverrideTable,
    constants::{
        CHROMATOGRAM_COUNT, CHROMATOGRAM_DATA_POINT_COUNT, SPECTRUM_COUNT,
        SPECTRUM_DATA_POINT_COUNT, WAVELENGTH_SPECTRUM_COUNT, WAVELENGTH_SPECTRUM_DATA_ARRAYS_NAME,
    },
    grid::GridPolicyTable,
    param::ControlledVocabularyEntry,
    peak_series::{ArrayIndex, BufferContext, ToMzPeakDataSeries, array_map_to_schema_arrays},
    validation::DigestSummary,
    writer::{base::GenericDataArrayWriter, builder::SpectrumFieldVisitors},
};
use crate::{
    chunk_series::{ArrowArrayChunk, ChunkingStrategy},
    constants::{
        CHROMATOGRAM_ARRAY_INDEX, SPECTRUM_ARRAY_INDEX, WAVELENGTH_SPECTRUM_ARRAY_INDEX,
        WAVELENGTH_SPECTRUM_DATA_POINT_COUNT,
    },
    validation::SHA512HashingStream,
};

mod array_buffer;
mod base;
mod builder;
mod mini_peak;
mod split;
mod visitor;

pub use array_buffer::{
    ArrayBufferWriter, ArrayBufferWriterVariants, ArrayBuffersBuilder, ChunkBuffers, PointBuffers,
};
pub use base::AbstractMzPeakWriter;
pub use builder::{ArrayConversionHelper, MzPeakWriterBuilder, WriteBatchConfig};
pub use split::UnpackedMzPeakWriterType;

pub use visitor::{
    ActivationBuilder, AuxiliaryArrayBuilder, CURIEBuilder, ChromatogramBuilder,
    ChromatogramDetailsBuilder, CustomBuilderFromParameter, CustomBuilderFromParameterDerived,
    IsolationWindowBuilder, ParamBuilder, ParamListBuilder, ParamValueBuilder, PrecursorBuilder,
    ScanBuilder, ScanWindowBuilder, SelectedIonBuilder, SpectrumBuilder, SpectrumDetailsBuilder,
    SpectrumVisitor, StructVisitor, StructVisitorBuilder, VisitorBase, WavelengthSpectrumBuilder,
    inflect_cv_term_to_column_name,
};

pub(crate) use base::implement_mz_metadata;
pub(crate) use mini_peak::MiniPeakWriterType;

/*
Internal helper function that, given an iterator over spectra, will
perform the requested overrides and encodings to the data buffers and
construct a Parquet schema.
*/
struct ArrayTypesSampler<'a> {
    overrides: &'a BufferOverrideTable,
    use_chunked_encoding: Option<&'a ChunkingStrategy>,
    is_profile: i32,
    grid_policy: Option<&'a GridPolicyTable>,
}

impl<'a> ArrayTypesSampler<'a> {
    fn new(
        overrides: &'a BufferOverrideTable,
        use_chunked_encoding: Option<&'a ChunkingStrategy>,
        grid_policy: Option<&'a GridPolicyTable>,
    ) -> Self {
        Self {
            overrides,
            use_chunked_encoding,
            is_profile: 0,
            grid_policy,
        }
    }

    fn from_binary_array_map(
        &mut self,
        map: &BinaryArrayMap,
        context: BufferContext,
    ) -> Option<Vec<FieldRef>> {
        // generate a schema for this chunked
        if let Some(use_chunked_encoding) = self.use_chunked_encoding {
            let local_policy: Option<GridPolicyTable> = self.grid_policy.map(|policies| {
                policies
                    .iter()
                    .map(|(k, v)| {
                        let mut local_v = v.clone();
                        local_v.maximum_error_tolerance = None;
                        local_v.set_current_grid(local_v.model_from_array_map(map, None));
                        if local_v.current_grid().is_none() {
                            log::error!("Failed to produce a grid for {k} from {:?}", map.get(k));
                        }
                        (k.clone(), local_v)
                    })
                    .collect()
            });
            ArrowArrayChunk::from_arrays(
                0,
                None,
                context.main_axis(),
                map,
                use_chunked_encoding,
                self.overrides,
                false,
                false,
                None,
                local_policy.as_ref(),
            )
            .ok()
            .and_then(|(chunks, _aux_arrays, _)| {
                chunks.first().map(|c| {
                    c.to_schema(
                        context,
                        &[
                            use_chunked_encoding.clone(),
                            ChunkingStrategy::Basic { chunk_size: 50.0 },
                        ],
                        false,
                    )
                    .fields
                    .to_vec()
                })
            })
        } else {
            array_map_to_schema_arrays(
                context,
                map,
                map.get(&context.default_sorted_array())
                    .and_then(|a| a.data_len().ok())
                    .unwrap_or_default(),
                0,
                None,
                self.overrides,
            )
            .map(|r| r.0.to_vec())
            .ok()
        }
    }

    fn from_peak_type<T: ToMzPeakDataSeries + BuildFromArrayMap>(
        &mut self,
        peaks: &[T],
    ) -> Option<Vec<FieldRef>> {
        if self.use_chunked_encoding.is_some() {
            self.from_binary_array_map(
                &BuildArrayMapFrom::as_arrays(peaks),
                BufferContext::Spectrum,
            )
        } else {
            let fields: Vec<Arc<Field>> = T::to_fields()
                .into_iter()
                .cloned()
                .map(|field| {
                    if let Some(name) =
                        BufferName::from_field(BufferContext::Spectrum, field.clone())
                    {
                        self.overrides.map(&name).to_field()
                    } else {
                        field
                    }
                })
                .collect();

            Some(fields)
        }
    }

    fn visit_chromatogram(&mut self, chromatogram: &Chromatogram) -> Option<Vec<FieldRef>> {
        self.from_binary_array_map(&chromatogram.arrays, BufferContext::Chromatogram)
    }

    fn visit_spectrum<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    >(
        &mut self,
        s: MultiLayerSpectrum<C, D>,
        prefer_peaks: bool,
    ) -> Option<Vec<FieldRef>> {
        log::trace!("Sampling arrays from {}", s.id());
        if s.signal_continuity() == SignalContinuity::Profile {
            self.is_profile += 1;
        }

        if prefer_peaks {
            match s.peaks() {
                mzdata::spectrum::RefPeakDataLevel::Missing => None,
                mzdata::spectrum::RefPeakDataLevel::RawData(map) => {
                    self.from_binary_array_map(map, BufferContext::Spectrum)
                }
                mzdata::spectrum::RefPeakDataLevel::Centroid(peak_set_vec) => {
                    match crate::writer::base::centroid_arrays_beyond_peaks(&s) {
                        Some(map) => self.from_binary_array_map(map, BufferContext::Spectrum),
                        None => self.from_peak_type(peak_set_vec.as_slice()),
                    }
                }
                mzdata::spectrum::RefPeakDataLevel::Deconvoluted(peak_set_vec) => {
                    self.from_peak_type(peak_set_vec.as_slice())
                }
            }
        } else {
            s.raw_arrays()
                .and_then(|map| self.from_binary_array_map(map, BufferContext::Spectrum))
        }
    }

    fn sample_chromatogram_array_types(
        &mut self,
        iter: impl Iterator<Item = Chromatogram>,
    ) -> Vec<FieldRef> {
        let mut arrays: Vec<Arc<Field>> = Vec::new();

        let field_it = iter.flat_map(|s| self.visit_chromatogram(&s)).flatten();

        for field in field_it {
            if !arrays.iter().any(|f| f.name() == field.name()) {
                if let Some(buffer) =
                    BufferName::from_field(BufferContext::Chromatogram, field.clone())
                {
                    log::trace!("Adding {buffer:?} to schema")
                }
                arrays.push(field);
            }
        }

        arrays
    }

    fn sample_spectrum_array_types<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    >(
        &mut self,
        iter: impl Iterator<Item = MultiLayerSpectrum<C, D>>,
        prefer_peaks: bool,
    ) -> Vec<FieldRef> {
        let mut arrays: Vec<Arc<Field>> = Vec::new();

        let field_it = iter
            .flat_map(|s| self.visit_spectrum(s, prefer_peaks))
            .flatten();

        for field in field_it {
            if !arrays.iter().any(|f| f.name() == field.name()) {
                if let Some(buffer) = BufferName::from_field(BufferContext::Spectrum, field.clone())
                {
                    log::trace!("Adding {buffer:?} to schema")
                }
                arrays.push(field);
            }
        }

        if self.is_profile > 0 {
            log::debug!("Detected profile spectra");
        }
        arrays
    }
}

/// Collect arrays fields from an iterator of chromatograms to prepare the data file schema.
///
/// This consumes the entire iterator.
///
/// # Arguments
/// `reader`: The stream of chromatograms to read from
/// `overrides`: The array mapping rules override array data types.
/// `use_chunked_encoding`: The chunk encoding format to use, if any
pub fn sample_array_types_from_chromatograms<I: Iterator<Item = Chromatogram>>(
    iter: I,
    overrides: &BufferOverrideTable,
    use_chunked_encoding: Option<&ChunkingStrategy>,
) -> Vec<Arc<Field>> {
    ArrayTypesSampler::new(overrides, use_chunked_encoding, None)
        .sample_chromatogram_array_types(iter)
}

/// Collect arrays fields from spectra in a [`StreamingSpectrumIterator`] to prepare
/// the data file schema.
///
/// This consumes only the next 10 spectra.
///
/// # Arguments
/// `reader`: The stream of spectra to read from
/// `overrides`: The array mapping rules override array data types.
/// `use_chunked_encoding`: The chunk encoding format to use, if any
pub fn sample_array_types_from_spectrum_stream<
    C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    I: Iterator<Item = MultiLayerSpectrum<C, D>>,
>(
    reader: &mut StreamingSpectrumIterator<C, D, MultiLayerSpectrum<C, D>, I>,
    overrides: &BufferOverrideTable,
    use_chunked_encoding: Option<&ChunkingStrategy>,
    grid_policies: Option<&GridPolicyTable>,
) -> Vec<Arc<Field>>
where
    MultiLayerSpectrum<C, D>: Clone,
{
    reader.populate_buffer(10);
    let mut sampler = ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies);
    sampler.sample_spectrum_array_types(reader.iter_buffer().cloned(), false)
}

/// Collect arrays fields from spectra in a [`RandomAccessSpectrumSource`] to prepare
/// the data file schema.
///
/// This examines the first, 100th, and middle spectrum from `reader`.
///
/// # Arguments
/// `reader`: The stream of spectra to read from
/// `overrides`: The array mapping rules override array data types.
/// `use_chunked_encoding`: The chunk encoding format to use, if any
/// `prefer_peaks`: Try to build array information from the most refined peak data representation available, falling
/// back to
pub fn sample_array_types_from_spectrum_source<
    C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
    R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
>(
    reader: &mut R,
    overrides: &BufferOverrideTable,
    use_chunked_encoding: Option<&ChunkingStrategy>,
    prefer_peaks: bool,
    grid_policies: Option<&GridPolicyTable>,
) -> Vec<Arc<Field>> {
    let n = reader.len();
    if n == 0 {
        return Vec::new();
    }

    if n > 50 {
        let pts = [0, 100.min(n - 1), n / 4, n / 2, (n / 2 + n / 4)];
        log::trace!("{n} spectra detected, sampling arrays from control points {pts:?}");
        let it = pts
            .into_iter()
            .flat_map(|i| reader.get_spectrum_by_index(i));
        ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies)
            .sample_spectrum_array_types(it, prefer_peaks)
    } else {
        log::trace!("{n} spectra detected, sampling arrays from all entries");
        let it = reader.iter();
        let fields = ArrayTypesSampler::new(overrides, use_chunked_encoding, grid_policies)
            .sample_spectrum_array_types(it, prefer_peaks);
        reader.reset();
        fields
    }
}

/// Array type inference from inputs
impl MzPeakWriterBuilder {
    /// Check the kinds of arrays to expect from sampled spectra *without* updating any configurations.
    ///
    /// This is useful for planning how to extract certain higher order configuration states like grid
    /// encoding policies.
    pub fn check_spectrum_array_types<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
    >(
        &self,
        reader: &mut R,
    ) -> HashSet<ArrayType> {
        let fields =
            sample_array_types_from_spectrum_source(reader, &Default::default(), None, false, None);
        fields
            .into_iter()
            .flat_map(|f| BufferName::from_field(BufferContext::Spectrum, f))
            .map(|b| b.array_type)
            .collect()
    }

    /// Collect arrays fields from spectra in a [`RandomAccessSpectrumSource`] to prepare
    /// the data file schema.
    ///
    /// This examines the first, 100th, and middle spectrum from `reader`.
    ///
    /// # Arguments
    /// `reader`: The stream of spectra to read from
    pub fn sample_array_types_from_spectrum_source<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        reader: &mut R,
    ) -> Self {
        let fields = sample_array_types_from_spectrum_source(
            reader,
            &self.spectrum_overrides(),
            self.chunked_encoding.as_ref(),
            false,
            self.spectrum_arrays.grid_policies_ref(),
        );

        for f in fields {
            log::debug!("Adding field spectrum array field {f:?}");
            self = self.add_spectrum_field(f);
        }

        self
    }

    pub fn register_spectrum_peak_type<T: ToMzPeakDataSeries>(mut self) -> Self {
        self.spectrum_peak_arrays = self.spectrum_peak_arrays.add_peak_type::<T>();
        self
    }

    pub fn sample_array_types_for_peaks_from_spectrum_source<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        R: RandomAccessSpectrumSource<C, D, MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        reader: &mut R,
    ) -> Self {
        for f in sample_array_types_from_spectrum_source(
            reader,
            &self.spectrum_peak_overrides(),
            self.peaks_chunked_encoding.as_ref(),
            true,
            self.spectrum_peak_arrays.grid_policies_ref(),
        ) {
            log::debug!("Adding field spectrum peak field {f:?}");
            self.spectrum_peak_arrays = self.spectrum_peak_arrays.add_field(f);
        }
        self
    }

    /// Collect arrays fields from spectra in a [`StreamingSpectrumIterator`] to prepare
    /// the data file schema.
    ///
    /// This consumes only the next 10 spectra.
    ///
    /// # Arguments
    /// `reader`: The stream of spectra to read from
    pub fn sample_array_types_from_spectrum_stream<
        C: CentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<CentroidPeak>,
        D: DeconvolutedCentroidLike + ToMzPeakDataSeries + BuildFromArrayMap + From<DeconvolutedPeak>,
        I: Iterator<Item = MultiLayerSpectrum<C, D>>,
    >(
        mut self,
        reader: &mut StreamingSpectrumIterator<C, D, MultiLayerSpectrum<C, D>, I>,
    ) -> Self
    where
        MultiLayerSpectrum<C, D>: Clone,
    {
        let fields = sample_array_types_from_spectrum_stream(
            reader,
            &self.spectrum_overrides(),
            self.chunked_encoding.as_ref(),
            self.spectrum_arrays.grid_policies_ref(),
        );

        for f in fields {
            self = self.add_spectrum_field(f);
        }

        self
    }

    /// Collect arrays fields from an iterator of chromatograms to prepare the data file schema.
    ///
    /// This consumes the entire iterator.
    ///
    /// # Arguments
    /// `reader`: The stream of chromatograms to read from
    pub fn sample_array_types_from_chromatograms<I: Iterator<Item = Chromatogram>>(
        mut self,
        iter: I,
    ) -> Self {
        let fields = sample_array_types_from_chromatograms(
            iter,
            &self.chromatogram_overrides(),
            self.chromatogram_chunked_encoding.as_ref(),
        );
        for f in fields {
            self = self.add_chromatogram_field(f);
        }
        self
    }
}

/// Write an mzPeak archive to an uncompressed ZIP archive
pub struct MzPeakWriterType<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries = CentroidPeak,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries = DeconvolutedPeak,
> {
    archive_writer: Option<ArrowWriter<SHA512HashingStream<ZipArchiveWriter<W>>>>,
    spectrum_data_buffers: ArrayBufferWriterVariants,
    spectrum_peaks_writer: Option<MiniPeakWriterType<fs::File>>,

    chromatogram_data_buffers: ArrayBufferWriterVariants,
    wavelength_spectrum_data_buffers: Option<GenericDataArrayWriter>,

    spectrum_metadata_buffer: SpectrumBuilder,
    chromatogram_metadata_buffer: ChromatogramBuilder,
    wavelength_spectrum_metadata_buffer: WavelengthSpectrumBuilder,

    use_chunked_encoding: Option<ChunkingStrategy>,
    use_chromatogram_chunked_encoding: Option<ChunkingStrategy>,

    buffer_size: usize,
    shuffle_mz: bool,
    compression: Compression,
    encryption_properties: HashMap<String, Arc<FileEncryptionProperties>>,

    #[allow(unused)]
    write_batch_config: WriteBatchConfig,
    mz_metadata: FileMetadataConfig,
    controlled_vocabularies: Vec<ControlledVocabularyEntry>,
    _t: PhantomData<(C, D)>,
    digest_summaries: Vec<DigestSummary>,
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> AbstractMzPeakWriter for MzPeakWriterType<W, C, D>
{
    fn append_key_value_metadata(&mut self, key: String, value: Option<String>) {
        self.archive_writer
            .as_mut()
            .unwrap()
            .append_key_value_metadata(KeyValue::new(key, value));
    }

    fn use_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.use_chunked_encoding.as_ref()
    }

    fn use_chromatogram_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.use_chromatogram_chunked_encoding.as_ref()
    }

    fn use_chunked_encoding_for_peaks(&self) -> Option<&ChunkingStrategy> {
        self.spectrum_peaks_writer
            .as_ref()
            .and_then(|v| v.buffers().chunking_strategy())
    }

    fn spectrum_entry_buffer_mut(&mut self) -> &mut SpectrumBuilder {
        &mut self.spectrum_metadata_buffer
    }

    fn spectrum_data_buffer_mut(&mut self) -> &mut ArrayBufferWriterVariants {
        &mut self.spectrum_data_buffers
    }

    fn check_data_buffer(&mut self) -> io::Result<()> {
        if self.spectrum_counter() % (self.buffer_size as u64) == 0 {
            log::debug!(
                "Flushing data buffer. {} spectra written so far. {} rows in the buffer",
                self.spectrum_counter(),
                self.buffered_spectrum_data()
            );
            self.flush_data_arrays()?;
        }
        Ok(())
    }

    fn spectrum_counter(&self) -> u64 {
        self.spectrum_metadata_buffer.index_counter()
    }

    fn spectrum_precursor_counter(&self) -> u64 {
        self.spectrum_metadata_buffer.precursor_index_counter()
    }

    fn spectrum_peak_writer(&mut self) -> Option<&mut MiniPeakWriterType<fs::File>> {
        self.spectrum_peaks_writer.as_mut()
    }

    fn chromatogram_counter(&self) -> u64 {
        self.chromatogram_metadata_buffer.index_counter()
    }

    fn chromatogram_entry_buffer_mut(&mut self) -> &mut ChromatogramBuilder {
        &mut self.chromatogram_metadata_buffer
    }

    fn chromatogram_data_buffer_mut(&mut self) -> &mut ArrayBufferWriterVariants {
        &mut self.chromatogram_data_buffers
    }

    fn wavelength_data_buffer_mut(&mut self) -> &mut GenericDataArrayWriter {
        if self.wavelength_spectrum_data_buffers.is_some() {
            return self.wavelength_spectrum_data_buffers.as_mut().unwrap();
        } else {
            let writer = self.make_wavelength_data_writer();
            self.wavelength_spectrum_data_buffers = Some(writer);
            self.wavelength_spectrum_data_buffers.as_mut().unwrap()
        }
    }

    fn wavelength_entry_buffer_mut(&mut self) -> &mut WavelengthSpectrumBuilder {
        &mut self.wavelength_spectrum_metadata_buffer
    }

    fn set_spectrum_peak_writer(&mut self, writer: MiniPeakWriterType<fs::File>) {
        self.spectrum_peaks_writer = Some(writer);
    }

    fn write_batch_config(&self) -> WriteBatchConfig {
        self.write_batch_config
    }

    fn compression(&self) -> Compression {
        self.compression
    }

    fn shuffle_mz(&self) -> bool {
        self.shuffle_mz
    }

    fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    fn encryption_properties(&self) -> &HashMap<String, Arc<FileEncryptionProperties>> {
        &self.encryption_properties
    }

    fn add_index_metadata(
        &mut self,
        key: &str,
        value: &impl serde::Serialize,
    ) -> Result<(), serde_json::Error> {
        if let Some(v) = self.archive_writer.as_mut() {
            v.inner_mut().get_mut().add_index_metadata(key, value)
        } else {
            Ok(())
        }
    }

    fn mz_metadata(&self) -> &FileMetadataConfig {
        &self.mz_metadata
    }

    fn controlled_vocabularies(&self) -> &[ControlledVocabularyEntry] {
        &self.controlled_vocabularies
    }

    fn controlled_vocabularies_mut(&mut self) -> &mut Vec<ControlledVocabularyEntry> {
        &mut self.controlled_vocabularies
    }
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> MSDataFileMetadata for MzPeakWriterType<W, C, D>
{
    mzdata::delegate_impl_metadata_trait!(mz_metadata);
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> MzPeakWriterType<W, C, D>
{
    pub fn builder() -> MzPeakWriterBuilder {
        MzPeakWriterBuilder::default()
    }

    pub fn new(
        writer: W,
        spectrum_buffers_builder: ArrayBuffersBuilder,
        chromatogram_buffers_builder: ArrayBuffersBuilder,
        buffer_size: usize,
        mask_zero_intensity_runs: bool,
        shuffle_mz: bool,
        use_chunked_encoding: Option<ChunkingStrategy>,
        use_chromatogram_chunked_encoding: Option<ChunkingStrategy>,
        compression: Compression,
        spectrum_peak_buffers_builder: ArrayBuffersBuilder,
        write_batch_config: WriteBatchConfig,
        spectrum_fields: SpectrumFieldVisitors,
        encryption_properties: HashMap<String, Arc<FileEncryptionProperties>>,
    ) -> Self {
        let mut spectrum_metadata_buffer = SpectrumBuilder::default();
        spectrum_metadata_buffer.add_visitors_from(spectrum_fields);

        let spectrum_buffers: ArrayBufferWriterVariants = if use_chunked_encoding.is_some() {
            spectrum_buffers_builder
                .build_chunked(
                    Arc::new(Schema::empty()),
                    BufferContext::Spectrum,
                    mask_zero_intensity_runs,
                )
                .into()
        } else {
            let spectrum_buffers = spectrum_buffers_builder.build(
                Arc::new(Schema::empty()),
                BufferContext::Spectrum,
                mask_zero_intensity_runs,
            );
            spectrum_buffers.into()
        };

        let chromatogram_buffers: ArrayBufferWriterVariants =
            if use_chromatogram_chunked_encoding.is_some() {
                chromatogram_buffers_builder
                    .build_chunked(
                        Arc::new(Schema::empty()),
                        BufferContext::Chromatogram,
                        false,
                    )
                    .into()
            } else {
                chromatogram_buffers_builder
                    .build(
                        Arc::new(Schema::empty()),
                        BufferContext::Chromatogram,
                        false,
                    )
                    .into()
            };

        let mut writer = ZipArchiveWriter::new(writer);
        writer.start_spectrum_data().unwrap();

        let spectrum_data_encryption_props = encryption_properties
            .get(&FileEntry::from(MzPeakArchiveType::SpectrumDataArrays).name)
            .cloned();

        let data_props = Self::spectrum_data_writer_props(
            &spectrum_buffers,
            spectrum_buffers.index_path(),
            shuffle_mz,
            use_chunked_encoding.as_ref(),
            compression,
            write_batch_config,
            spectrum_data_encryption_props,
        );

        let peak_buffer_file =
            tempfile::tempfile().expect("Failed to create temporary file to write peaks to");
        let separate_peak_writer = Self::make_peaks_writer(
            peak_buffer_file,
            spectrum_peak_buffers_builder,
            write_batch_config,
            compression,
            spectrum_buffers.include_time(),
            shuffle_mz,
            buffer_size,
            &encryption_properties,
        )
        .map_err(|e| log::error!("Failed to open peak writer: {e}"))
        .ok();

        let mut this = Self {
            archive_writer: Some(
                ArrowWriter::try_new_with_options(
                    SHA512HashingStream::new(writer),
                    spectrum_buffers.schema().clone(),
                    ArrowWriterOptions::new().with_properties(data_props),
                )
                .unwrap(),
            ),
            spectrum_peaks_writer: separate_peak_writer,
            use_chunked_encoding,
            use_chromatogram_chunked_encoding,
            spectrum_metadata_buffer,
            spectrum_data_buffers: spectrum_buffers,
            chromatogram_data_buffers: chromatogram_buffers,
            chromatogram_metadata_buffer: Default::default(),
            buffer_size,
            shuffle_mz,
            mz_metadata: Default::default(),
            compression,
            write_batch_config,
            wavelength_spectrum_data_buffers: None,
            wavelength_spectrum_metadata_buffer: Default::default(),
            _t: PhantomData,
            encryption_properties,
            controlled_vocabularies: vec![
                ControlledVocabulary::MS.into(),
                ControlledVocabulary::UO.into(),
            ],
            digest_summaries: Vec::new(),
        };
        this.add_spectrum_array_metadata();
        this
    }

    implement_mz_metadata!();

    fn add_spectrum_array_metadata(&mut self) {
        let spectrum_array_index: ArrayIndex = self.spectrum_data_buffers.as_array_index();
        self.append_key_value_metadata(
            SPECTRUM_ARRAY_INDEX.into(),
            spectrum_array_index.to_json().into(),
        );
    }

    fn add_chromatogram_array_metadata(&mut self) {
        let chromatogram_array_index: ArrayIndex = self.chromatogram_data_buffers.as_array_index();
        self.append_key_value_metadata(
            CHROMATOGRAM_ARRAY_INDEX.into(),
            Some(chromatogram_array_index.to_json()),
        );
    }

    /// Write a `spectrum` to the MzPeak file
    ///
    /// Data may be buffered until the spectrum data file is ready to be written, but the spectrum data file
    /// is likely being actively written out as the the buffer grows.
    ///
    /// # See also
    /// [`AbstractMzPeakWriter::write_spectrum`]
    pub fn write_spectrum<
        A: ToMzPeakDataSeries + CentroidLike,
        B: ToMzPeakDataSeries + DeconvolutedCentroidLike,
        S: SpectrumLike<A, B> + 'static,
    >(
        &mut self,
        spectrum: &S,
    ) -> io::Result<()> {
        AbstractMzPeakWriter::write_spectrum(self, spectrum)
    }

    fn flush_data_arrays(&mut self) -> io::Result<()> {
        let use_chunks = self.use_chunked_encoding().is_some();
        let nb_rows = self
            .write_batch_config
            .row_group_size
            .unwrap_or(DEFAULT_MAX_ROW_GROUP_SIZE);
        for batch in self.spectrum_data_buffers.drain() {
            if let Some(writer) = self.archive_writer.as_mut() {
                if writer.in_progress_rows() + batch.num_rows() > nb_rows {
                    log::debug!(
                        "Flushing row group buffer with approximately {} bytes, row group would have split entry",
                        writer.in_progress_size()
                    );
                    writer.flush()?;
                }
                writer.write(&batch)?;
                if writer.in_progress_size() > 512_000_000 && use_chunks {
                    log::debug!(
                        "Flushing row group buffer with approximately {} bytes",
                        writer.in_progress_size()
                    );
                    writer.flush()?;
                }
            } else {
                panic!("Attempted to write spectrum data but writer does not exist");
            }
        }
        Ok(())
    }

    /// Get the count of waiting spectrum data rows
    pub fn buffered_spectrum_data(&self) -> usize {
        self.spectrum_data_buffers.len()
    }

    fn write_struct_arrays(&mut self, arrays: Arc<dyn Array>) -> io::Result<()> {
        let batch = RecordBatch::from(arrays.as_struct());
        self.archive_writer.as_mut().unwrap().write(&batch)?;
        Ok(())
    }

    fn flush_chromatogram_data_records(&mut self) -> io::Result<()> {
        let nb_rows = self
            .write_batch_config
            .row_group_size
            .unwrap_or(DEFAULT_MAX_ROW_GROUP_SIZE);
        for batch in self.chromatogram_data_buffers.drain() {
            if let Some(writer) = self.archive_writer.as_mut() {
                if writer.in_progress_rows() + batch.num_rows() > nb_rows {
                    log::debug!(
                        "Flushing row group buffer with approximately {} bytes, row group would have split entry",
                        writer.in_progress_size()
                    );
                    writer.flush()?;
                }
                writer.write(&batch)?;
            } else {
                panic!("Attempted to write spectrum data but writer does not exist");
            }
        }
        Ok(())
    }

    fn wrap_writer(
        writer: ZipArchiveWriter<W>,
        metadata_fields: Arc<Schema>,
        encryption_props: Option<Arc<FileEncryptionProperties>>,
    ) -> io::Result<ArrowWriter<SHA512HashingStream<ZipArchiveWriter<W>>>> {
        Ok(ArrowWriter::try_new_with_options(
            SHA512HashingStream::new(writer),
            metadata_fields.clone(),
            ArrowWriterOptions::new().with_properties(Self::spectrum_metadata_writer_props(
                &metadata_fields,
                encryption_props,
            )),
        )?)
    }

    fn take_writer(
        &mut self,
    ) -> Result<Option<(DigestSummary, ZipArchiveWriter<W>)>, parquet::errors::ParquetError> {
        self.archive_writer
            .take()
            .map(|v| v.into_inner())
            .transpose()
            .map(|v| {
                v.and_then(|v| {
                    let checksum = v.digest();
                    let mut v = v.into_inner();
                    v.index_mut()
                        .last_entry_mut()
                        .map(|v| v.checksum = Some(checksum.digest.clone()));
                    Some((checksum, v))
                })
            })
    }

    fn finish_parquet_inner(
        &mut self,
    ) -> Result<ZipArchiveWriter<W>, parquet::errors::ParquetError> {
        if self.archive_writer.is_some() {
            self.flush_data_arrays()?;
            self.append_key_value_metadata(
                SPECTRUM_COUNT.into(),
                Some(self.spectrum_counter().to_string()),
            );
            let n_p = self.spectrum_data_buffers.point_count();
            self.append_key_value_metadata(SPECTRUM_DATA_POINT_COUNT.into(), Some(n_p.to_string()));

            let (mut checksum, mut writer) = self.take_writer()?.unwrap();
            self.digest_summaries.push(checksum);

            if let Some(peak_file_writer) = self.spectrum_peaks_writer.take() {
                let mut peak_file = peak_file_writer.finish()?;
                log::trace!("Copying peaks file into zip archive");
                peak_file.rewind()?;
                writer.add_file_from_read(
                    &mut peak_file,
                    Some(&MzPeakArchiveType::SpectrumPeakDataArrays.tag_file_suffix()),
                    Some(MzPeakArchiveType::SpectrumPeakDataArrays.into()),
                )?;
            }

            // ----------------------------------------------
            {
                writer.start_spectrum_metadata().unwrap();
                let metadata_fields = self.spectrum_metadata_buffer.spectrum().schema();
                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();

                writer.current_entry_mut().unwrap().column_mapping = self
                    .spectrum_metadata_buffer
                    .spectrum_metadata_columns()
                    .into();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);
                let s = self.spectrum_metadata_buffer.finish_spectrum();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                self.append_key_value_metadata(
                    SPECTRUM_COUNT.into(),
                    Some(self.spectrum_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------

            {
                writer
                    .start_for_entry(FileEntry::from(MzPeakArchiveType::SpectrumMetadataScans))
                    .unwrap();
                writer.current_entry_mut().unwrap().column_mapping =
                    self.spectrum_metadata_buffer.scan_metadata_columns().into();

                let metadata_fields = self.spectrum_metadata_buffer.scan().schema();

                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();

                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.spectrum_metadata_buffer.finish_scan();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                self.append_key_value_metadata(
                    SPECTRUM_COUNT.into(),
                    Some(self.spectrum_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------
            {
                writer
                    .start_for_entry(FileEntry::from(
                        MzPeakArchiveType::SpectrumMetadataPrecursors,
                    ))
                    .unwrap();
                writer.current_entry_mut().unwrap().column_mapping = self
                    .spectrum_metadata_buffer
                    .precursor_metadata_columns()
                    .into();

                let metadata_fields = self.spectrum_metadata_buffer.precursor().schema();

                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.spectrum_metadata_buffer.finish_precursor();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                self.append_key_value_metadata(
                    SPECTRUM_COUNT.into(),
                    Some(self.spectrum_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------
            {
                writer
                    .start_for_entry(FileEntry::from(
                        MzPeakArchiveType::SpectrumMetadataSelectedIons,
                    ))
                    .unwrap();
                writer.current_entry_mut().unwrap().column_mapping = self
                    .spectrum_metadata_buffer
                    .selected_ion_metadata_columns()
                    .into();

                let metadata_fields = self.spectrum_metadata_buffer.selected_ion().schema();

                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name))
                    .cloned();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.spectrum_metadata_buffer.finish_selected_ion();
                self.write_struct_arrays(s)?;
                self.append_metadata();
                self.append_key_value_metadata(
                    SPECTRUM_COUNT.into(),
                    Some(self.spectrum_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);
            }
            // ----------------------------------------------

            if !self.wavelength_spectrum_metadata_buffer.is_empty() {
                // ----------------------------------------------

                let mut entry = FileEntry::from(MzPeakArchiveType::WavelengthSpectrumMetadata);
                entry.column_mapping = self
                    .wavelength_spectrum_metadata_buffer
                    .spectrum_metadata_columns()
                    .into();

                let encryption_props = self.encryption_properties.get(entry.name.as_str()).cloned();

                writer
                    .start_for_entry(entry)
                    .map_err(|e| io::Error::other(e))?;
                let metadata_fields = self.wavelength_spectrum_metadata_buffer.spectrum().schema();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                self.append_key_value_metadata(
                    WAVELENGTH_SPECTRUM_DATA_POINT_COUNT.into(),
                    Some(
                        self.wavelength_spectrum_data_buffers
                            .as_ref()
                            .unwrap()
                            .point_count()
                            .to_string(),
                    ),
                );

                self.append_key_value_metadata(
                    WAVELENGTH_SPECTRUM_COUNT.into(),
                    Some(self.wavelength_spectrum_metadata_buffer.len().to_string()),
                );

                self.append_metadata();

                let arrays = self.wavelength_spectrum_metadata_buffer.finish_spectrum();
                self.write_struct_arrays(arrays)?;
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let mut entry = FileEntry::from(MzPeakArchiveType::WavelengthSpectrumMetadataScans);
                entry.column_mapping = self
                    .wavelength_spectrum_metadata_buffer
                    .scan_metadata_columns()
                    .into();

                let encryption_props = self.encryption_properties.get(entry.name.as_str()).cloned();

                writer
                    .start_for_entry(entry)
                    .map_err(|e| io::Error::other(e))?;
                let metadata_fields = self.wavelength_spectrum_metadata_buffer.scan().schema();
                self.archive_writer = Some(ArrowWriter::try_new_with_options(
                    SHA512HashingStream::new(writer),
                    metadata_fields.clone(),
                    ArrowWriterOptions::new().with_properties(
                        Self::spectrum_metadata_writer_props(&metadata_fields, encryption_props),
                    ),
                )?);

                self.append_key_value_metadata(
                    WAVELENGTH_SPECTRUM_COUNT.into(),
                    Some(self.wavelength_spectrum_metadata_buffer.len().to_string()),
                );

                self.append_metadata();

                let arrays = self.wavelength_spectrum_metadata_buffer.finish_scan();
                self.write_struct_arrays(arrays)?;
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let entry = FileEntry::new(
                    WAVELENGTH_SPECTRUM_DATA_ARRAYS_NAME.into(),
                    EntityType::WavelengthSpectrum,
                    DataKind::DataArray,
                );
                writer
                    .start_for_entry(entry)
                    .map_err(|e| io::Error::other(e))?;

                let schema_props =
                    if let Some(buffers) = self.wavelength_spectrum_data_buffers.as_ref() {
                        let encryption_props = self
                            .encryption_properties
                            .get(
                                FileEntry::from(MzPeakArchiveType::WavelengthSpectrumDataArrays)
                                    .name
                                    .as_str(),
                            )
                            .cloned();
                        let schema = buffers.schema().clone();
                        let props = Self::generic_data_writer_props(
                            buffers.buffers(),
                            BufferContext::WavelengthSpectrum
                                .index_field()
                                .name()
                                .to_string(),
                            buffers.use_chunked_encoding(),
                            self.compression,
                            &["wavelength"],
                            encryption_props,
                        );
                        Some((schema, props))
                    } else {
                        None
                    };
                if let Some((schema, props)) = schema_props {
                    self.archive_writer = Some(ArrowWriter::try_new_with_options(
                        SHA512HashingStream::new(writer),
                        schema,
                        ArrowWriterOptions::new().with_properties(props),
                    )?);
                    self.append_key_value_metadata(
                        WAVELENGTH_SPECTRUM_DATA_POINT_COUNT.into(),
                        Some(
                            self.wavelength_spectrum_data_buffers
                                .as_ref()
                                .unwrap()
                                .point_count()
                                .to_string(),
                        ),
                    );
                    self.append_key_value_metadata(
                        WAVELENGTH_SPECTRUM_ARRAY_INDEX.into(),
                        Some(
                            self.wavelength_spectrum_data_buffers
                                .as_ref()
                                .unwrap()
                                .as_array_index()
                                .to_json(),
                        ),
                    );

                    let buffers = self.wavelength_spectrum_data_buffers.as_mut().unwrap();
                    buffers.drain_into(self.archive_writer.as_mut().unwrap())?;

                    (checksum, writer) = self.take_writer()?.unwrap();
                    self.digest_summaries.push(checksum);
                }
            }

            if !self.chromatogram_metadata_buffer.is_empty() {
                // ----------------------------------------------

                writer.start_chromatogram_metadata().unwrap();
                let metadata_fields = self.chromatogram_metadata_buffer.chromatogram().schema();
                writer.current_entry_mut().unwrap().column_mapping = self
                    .chromatogram_metadata_buffer
                    .chromatogram_metadata_columns()
                    .into();
                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name).cloned());

                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.chromatogram_metadata_buffer.finish_chromatogram();
                self.write_struct_arrays(s)?;

                self.append_key_value_metadata(
                    CHROMATOGRAM_COUNT.into(),
                    Some(self.chromatogram_counter().to_string()),
                );
                self.append_key_value_metadata(
                    CHROMATOGRAM_DATA_POINT_COUNT.into(),
                    Some(self.chromatogram_data_buffers.point_count().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let mut entry = FileEntry::from(MzPeakArchiveType::ChromatogramMetadataPrecursors);
                entry.column_mapping = self
                    .chromatogram_metadata_buffer
                    .precursor_metadata_columns()
                    .into();
                let encryption_props = self.encryption_properties.get(&entry.name).cloned();

                writer.start_for_entry(entry).unwrap();

                let metadata_fields = self.chromatogram_metadata_buffer.precursor().schema();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);
                let s = self.chromatogram_metadata_buffer.finish_precursor();
                self.write_struct_arrays(s)?;

                self.append_key_value_metadata(
                    CHROMATOGRAM_COUNT.into(),
                    Some(self.chromatogram_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                let mut entry =
                    FileEntry::from(MzPeakArchiveType::ChromatogramMetadataSelectedIons);
                entry.column_mapping = self
                    .chromatogram_metadata_buffer
                    .selected_ion_metadata_columns()
                    .into();
                let encryption_props = self.encryption_properties.get(&entry.name).cloned();

                writer.start_for_entry(entry).unwrap();

                let metadata_fields = self.chromatogram_metadata_buffer.selected_ion().schema();
                self.archive_writer = Some(Self::wrap_writer(
                    writer,
                    metadata_fields,
                    encryption_props,
                )?);

                let s = self.chromatogram_metadata_buffer.finish_selected_ion();
                self.write_struct_arrays(s)?;

                self.append_key_value_metadata(
                    CHROMATOGRAM_COUNT.into(),
                    Some(self.chromatogram_counter().to_string()),
                );
                (checksum, writer) = self.take_writer()?.unwrap();
                self.digest_summaries.push(checksum);

                // ----------------------------------------------

                writer.start_chromatogram_data().unwrap();
                let encryption_props = writer
                    .current_entry()
                    .and_then(|v| self.encryption_properties.get(&v.name).cloned());

                self.archive_writer = Some(ArrowWriter::try_new_with_options(
                    SHA512HashingStream::new(writer),
                    self.chromatogram_data_buffers.schema().clone(),
                    ArrowWriterOptions::new().with_properties(
                        Self::chromatogram_data_writer_props(
                            &self.chromatogram_data_buffers,
                            BufferContext::Chromatogram.index_field().name().to_string(),
                            None,
                            self.compression,
                            encryption_props,
                        ),
                    ),
                )?);
                self.flush_chromatogram_data_records()?;
                self.add_chromatogram_array_metadata();
                self.append_key_value_metadata(
                    CHROMATOGRAM_DATA_POINT_COUNT.into(),
                    Some(self.chromatogram_data_buffers.point_count().to_string()),
                );
                self.append_metadata();
                if let Err(e) = self.copy_metadata_to_index() {
                    log::error!("Failed to copy metadata to file index: {e}");
                }
                (checksum, writer) = self.take_writer()?.unwrap();
                writer.flush()?;
                self.digest_summaries.push(checksum);
            }

            Ok(writer)
        } else {
            Err(parquet::errors::ParquetError::EOF(
                "Already closed file".into(),
            ))
        }
    }

    /// Finish writing Parquet files and metadata to the ZIP archive, flush the buffer,
    /// and return the ZIP archive writer.
    ///
    /// Use this method when you want to add additional files to the ZIP archive after
    /// the Parquet entries are finished.
    ///
    /// # Note
    /// It is the caller's responsibility to drop the returned [`ZipArchiveWriter`] to
    /// finish writing the ZIP archive
    pub fn finish_parquet(mut self) -> Result<ZipArchiveWriter<W>, parquet::errors::ParquetError> {
        self.finish_parquet_inner()
    }

    /// Finish writing the mzPeak archive, writing out the Parquet files, file index,
    /// and finalizes the ZIP archive.
    pub fn finish(&mut self) -> Result<(), parquet::errors::ParquetError> {
        if self.archive_writer.is_some() {
            let writer = self.finish_parquet_inner()?;
            writer.finish().unwrap();
            Ok(())
        } else {
            Err(parquet::errors::ParquetError::EOF(
                "Already closed file".into(),
            ))
        }
    }
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> Drop for MzPeakWriterType<W, C, D>
{
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            log::trace!("While dropping MzPeakWriterType: {e}")
        }
    }
}

impl<
    W: Write + Send + Seek,
    C: CentroidLike + ToMzPeakDataSeries,
    D: DeconvolutedCentroidLike + ToMzPeakDataSeries,
> SpectrumWriter<C, D> for MzPeakWriterType<W, C, D>
{
    fn write<S: SpectrumLike<C, D> + 'static>(&mut self, spectrum: &S) -> io::Result<usize> {
        self.write_spectrum(spectrum).map(|_| 1)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(w) = self.archive_writer.as_mut() {
            w.flush()?;
        }
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        self.finish()?;
        Ok(())
    }
}

pub type MzPeakWriter<W> = MzPeakWriterType<W, CentroidPeak, DeconvolutedPeak>;

#[cfg(test)]
mod test {
    use arrow::datatypes::{DataType, UInt64Type};
    use mzdata::{
        params::Unit,
        spectrum::{ArrayType, BinaryDataArrayType},
    };

    use crate::{
        BufferName, MzPeakReader, archive::FileEntry, buffer_descriptors::BufferPriority,
        peak_series::BufferFormat, reader::MzPeakSpectrumFacet,
    };

    use super::*;
    use std::io;

    #[test_log::test]
    fn test_chromatogram_time_unit_in_array_index() -> io::Result<()> {
        use mzdata::spectrum::{ChromatogramDescription, ChromatogramType, DataArray};
        let make = || {
            let mut arrays = BinaryArrayMap::new();
            let mut time = DataArray::from_name_and_type(&ArrayType::TimeArray, BinaryDataArrayType::Float64);
            time.extend(&[60.0f64, 120.0, 180.0, 240.0]).unwrap();
            time.unit = Unit::Second;
            arrays.add(time);
            let mut values = DataArray::from_name_and_type(&ArrayType::IntensityArray, BinaryDataArrayType::Float64);
            values.extend(&[10.0f64, 20.0, 30.0, 40.0]).unwrap();
            arrays.add(values);
            let descr = ChromatogramDescription {
                id: "TIC".into(),
                index: 0,
                chromatogram_type: ChromatogramType::TotalIonCurrentChromatogram,
                ..Default::default()
            };
            Chromatogram::new(descr, arrays)
        };

        for chunking in [None, Some(ChunkingStrategy::Delta { chunk_size: 50.0 })] {
            let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
            let builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder()
                .chromatogram_chunked_encoding(chunking.clone())
                .sample_array_types_from_chromatograms([make()].into_iter());
            let mut writer = builder.build(&mut buf, true);
            writer.write_chromatogram(&make())?;
            writer.finish()?;
            drop(writer);

            let mut reader = MzPeakReader::from_buf(buf.into_inner().into())?;
            let chrom = reader.get_chromatogram(0).unwrap();
            let time = chrom.arrays.get(&ArrayType::TimeArray).unwrap();
            assert_eq!(time.to_f64().unwrap().to_vec(), vec![60.0, 120.0, 180.0, 240.0], "{chunking:?}");
            let time_entries: Vec<_> = reader
                .metadata
                .chromatogram_array_indices()
                .iter()
                .filter(|e| e.array_type == ArrayType::TimeArray)
                .collect();
            assert!(!time_entries.is_empty(), "{chunking:?}: no time array in the index");
            for e in time_entries {
                assert_eq!(e.unit, Unit::Second, "{chunking:?}: {} ({:?})", e.path, e.buffer_format);
            }
        }
        Ok(())
    }

    #[test_log::test]
    fn test_isolation_window_target_only_round_trip() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
        let builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder()
            .sample_array_types_from_spectrum_source(&mut reader);
        let mut writer = builder.build(&mut buf, true);
        let mut n_windows = 0;
        writer.write_all_owned(reader.iter().map(|mut s| {
            // The source gives only the target m/z, no bounds
            if let Some(prec) = s.precursor_mut() {
                prec.isolation_window.lower_bound = 0.0;
                prec.isolation_window.upper_bound = 0.0;
                prec.isolation_window.flags = mzdata::spectrum::IsolationWindowState::Explicit;
                n_windows += 1;
            }
            s
        }))?;
        writer.finish()?;
        drop(writer);
        assert!(n_windows > 0);

        let mut reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        for i in 0..reader.len() {
            if let Some(prec) = reader.get_spectrum(i).unwrap().precursor() {
                let w = &prec.isolation_window;
                assert!(w.target > 0.0);
                assert_eq!(w.lower_bound, 0.0, "spectrum {i}: lower bound invented as {}", w.lower_bound);
                assert_eq!(w.upper_bound, 0.0, "spectrum {i}: upper bound invented as {}", w.upper_bound);
            }
        }
        Ok(())
    }

    #[test_log::test]
    fn test_array_sampling_with_transforms() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;

        let override_table_with_slof =
            ArrayConversionHelper::new(false, true, false, false, true, false)
                .create_type_overrides(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }));

        let fields = sample_array_types_from_spectrum_source(
            &mut reader,
            &override_table_with_slof,
            Some(&ChunkingStrategy::Delta { chunk_size: 50.0 }),
            false,
            None,
        );

        let mut i = 0;
        for f in fields.iter().cloned() {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if name.array_type == ArrayType::IntensityArray {
                    assert_eq!(
                        name.transform,
                        Some(crate::buffer_descriptors::BufferTransform::NumpressSLOF)
                    );
                    i += 1;
                }
            }
        }
        assert!(i > 0, "No intensity arrays found");

        Ok(())
    }

    #[test_log::test]
    fn test_array_type_sampling() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let overrides1 = BufferOverrideTable::default();
        let array_types =
            sample_array_types_from_spectrum_source(&mut reader, &overrides1, None, false, None);

        assert_eq!(array_types.len(), 3);
        let mz_buffer = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::MZArray,
            BinaryDataArrayType::Float64,
        )
        .with_unit(Unit::MZ);
        let intensity_buffer = BufferName::new(
            BufferContext::Spectrum,
            ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
        )
        .with_unit(Unit::DetectorCounts);
        for f in array_types {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if mz_buffer == name {
                } else if intensity_buffer == name {
                } else {
                    panic!("Unexpected {name:?}");
                }
            }
        }

        let array_types = sample_array_types_from_spectrum_source(
            &mut reader,
            &overrides1,
            Some(ChunkingStrategy::Delta { chunk_size: 50.0 }).as_ref(),
            false,
            None,
        );

        assert_eq!(array_types.len(), 6);
        for f in array_types {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if mz_buffer
                    .clone()
                    .with_format(BufferFormat::ChunkBoundsStart)
                    == name
                {
                } else if mz_buffer.clone().with_format(BufferFormat::ChunkBoundsEnd) == name {
                } else if mz_buffer.clone().with_format(BufferFormat::Chunk) == name {
                } else if mz_buffer.clone().with_format(BufferFormat::ChunkEncoding) == name {
                } else if intensity_buffer
                    .clone()
                    .with_format(BufferFormat::ChunkSecondary)
                    == name
                {
                } else {
                    panic!("Unexpected {name:?}");
                }
            }
        }

        let mut it = StreamingSpectrumIterator::new(reader.iter());

        let array_types = sample_array_types_from_spectrum_stream(&mut it, &overrides1, None, None);
        assert_eq!(array_types.len(), 3);
        for f in array_types {
            if let Some(name) = BufferName::from_field(BufferContext::Spectrum, f.clone()) {
                if mz_buffer == name {
                } else if intensity_buffer == name {
                } else {
                    panic!("Unexpected {name:?}");
                }
            }
        }

        let mut builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();
        builder = builder.sample_array_types_from_spectrum_stream(&mut it);
        if let DataType::Struct(fields) = builder.spectrum_arrays.dtype() {
            assert_eq!(fields.len(), 3);
        }
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_array_building() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();
        builder = builder
            .register_spectrum_peak_type::<CentroidPeak>()
            .sample_array_types_from_spectrum_source(&mut reader)
            // Don't collect ANY chromatogram array types, forcing them into the auxiliary arrays
            // .sample_array_types_from_chromatograms(reader.iter_chromatograms())
            .include_time_with_spectrum_data(true)
            .null_zeros(true)
            .shuffle_mz(true)
            .write_batch_size(Some(5))
            .dictionary_page_size(Some(2usize.pow(16)))
            .row_group_size(Some(2usize.pow(16)))
            .page_size(Some(2usize.pow(16)))
            .add_spectrum_activation_field(
                CustomBuilderFromParameter::from_spec(
                    mzdata::curie!(MS:1000045),
                    "collision energy",
                    DataType::Float64,
                )
                .with_unit_fixed(Unit::Electronvolt.to_curie()),
            );

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));
        writer.write_all_owned(reader.iter())?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }

        let mut zip_writer = writer.finish_parquet()?;

        // Write directly into a member file, but this circumvents the automatic checksum calculation
        zip_writer.start_other(&"example.config")?;
        zip_writer.write_all(b"<config><foo>some XML gobbledygook</foo></config>")?;

        // Create a new entry and add it directly from another `Read` implementer, which *does*
        // automatically checksum
        let job_entry = FileEntry::new(
            "job.sig".into(),
            crate::archive::EntityType::Other("other".into()),
            crate::archive::DataKind::Proprietary,
        );

        zip_writer.add_file_from_read(
            &mut b"some binary sludge".as_slice(),
            None::<&String>,
            Some(job_entry),
        )?;

        zip_writer.finish()?;

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        assert_eq!(reader.len(), new_reader.len());
        assert!(
            new_reader
                .metadata
                .spectra
                .auxiliary_array_counts
                .iter()
                .all(|z| *z == 0)
        );
        assert_eq!(new_reader.list_all_files_in_archive().len(), 13);
        let mut buf = Vec::new();
        new_reader
            .open_stream("example.config")?
            .read_to_end(&mut buf)?;
        assert_eq!(buf, b"<config><foo>some XML gobbledygook</foo></config>");
        reader.reset();
        new_reader.reset();

        for s in new_reader.metadata.spectrum_array_indices().iter() {
            if matches!(s.array_type, ArrayType::MZArray) {
                assert_eq!(s.sorting_rank, Some(1))
            }
        }

        for (a, b) in reader.iter().zip(new_reader.iter()) {
            assert_eq!(a.id(), b.id());
        }

        let chrom = new_reader.get_chromatogram(0).unwrap();
        for (name, arr) in chrom.arrays.iter() {
            assert_eq!(
                arr.data_len(),
                Ok(48),
                "{name:?} was not decoded properly or it did not have 48 points"
            );
        }

        let (state, failed) = new_reader.check_archive_integrity()?;
        assert!(
            state == None,
            "Overall validation status failed: {failed:?}. A file should be missing a checksum"
        );
        assert_eq!(
            failed.len(),
            1,
            "Failed file list is not empty: {failed:?}. Only one file should have failed because of missing checksum"
        );
        let (failed_entry, chk) = &failed[0];
        assert!(chk.is_some());
        assert!(failed_entry.checksum.is_none());
        assert_eq!(failed_entry.name, "example.config");
        Ok(())
    }

    /// A centroid spectrum carrying an ion mobility array, with its peak list built eagerly from
    /// the arrays the way the mzML reader does, must keep the ion mobility array on write.
    #[test_log::test]
    fn test_centroid_ion_mobility_arrays_kept() -> io::Result<()> {
        use mzdata::io::MemorySpectrumSource;
        use mzdata::spectrum::{DataArray, MultiLayerSpectrum, SignalContinuity};

        let make = |i: usize| {
            // Frame order: grouped by ion mobility, so m/z is not sorted overall
            let mzs: Vec<f64> = vec![300.0, 500.0, 200.0, 400.0];
            let ints: Vec<f32> = vec![10.0, 20.0, 30.0, 40.0];
            let ims: Vec<f64> = vec![0.8, 0.8, 1.1, 1.1];
            let mut arrays = BinaryArrayMap::default();
            for (t, dt) in [
                (ArrayType::MZArray, BinaryDataArrayType::Float64),
                (ArrayType::IntensityArray, BinaryDataArrayType::Float32),
                (ArrayType::MeanInverseReducedIonMobilityArray, BinaryDataArrayType::Float64),
            ] {
                let mut a = DataArray::from_name_and_type(&t, dt);
                match t {
                    ArrayType::MZArray => a.extend(&mzs).unwrap(),
                    ArrayType::IntensityArray => a.extend(&ints).unwrap(),
                    _ => a.extend(&ims).unwrap(),
                }
                arrays.add(a);
            }
            let mut s = MultiLayerSpectrum::<CentroidPeak, DeconvolutedPeak>::default();
            s.description.id = format!("scan={i}");
            s.description.index = i;
            s.description.signal_continuity = SignalContinuity::Centroid;
            s.arrays = Some(arrays);
            s.try_build_peaks().unwrap();
            assert!(s.peaks.is_some());
            s
        };
        let mut source: MemorySpectrumSource = MemorySpectrumSource::new((0..2).map(make).collect());

        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
        let builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder()
            .sample_array_types_for_peaks_from_spectrum_source(&mut source);
        let mut writer = builder.build(&mut buf, true);
        writer.write_all_owned(source.iter())?;
        writer.finish()?;
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        let peaks_entry = new_reader
            .file_index()
            .iter()
            .find(|e| e.entity_type == EntityType::Spectrum && e.data_kind == DataKind::Peaks)
            .cloned()
            .expect("peak file written");
        let mut n_im = 0;
        for batch in new_reader.open_parquet(&peaks_entry.name)?.build()? {
            let batch = batch.unwrap();
            let point = batch.column(0).as_struct();
            let im = point
                .column_by_name("mean_inverse_reduced_ion_mobility")
                .expect("ion mobility column in peak file");
            n_im += im.len() - im.null_count();
        }
        assert_eq!(n_im, 8);
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_wavelengths() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));
        let mut reader = mzdata::MZReader::open_path(
            "test/data/TOFsulfasMS4GHzDualMode+DADSpectra+UVSignal272-NoProfile.mzML",
        )?;
        let builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));
        writer.write_all_owned(reader.iter())?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }

        writer.finish()?;
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        let wl_meta_entry = new_reader.file_index().iter().find(|entry| {
            entry.entity_type == EntityType::WavelengthSpectrum
                && entry.data_kind == DataKind::Metadata
        });
        assert!(wl_meta_entry.is_some());
        let wl_meta_entry = wl_meta_entry.unwrap();
        let batches = new_reader.open_parquet(&wl_meta_entry.name)?.build()?;
        for batch in batches {
            let spectra = batch.unwrap();
            let indices = spectra.column(0).as_primitive::<UInt64Type>();
            assert_eq!(indices.len(), 520);
            assert_eq!(arrow::compute::min(indices).unwrap(), 0);
            assert_eq!(arrow::compute::max(indices).unwrap(), 519);
        }

        let facet = new_reader.wavelength_facet(1).unwrap();
        let entry = facet
            .metadata()
            .array_indices
            .get(&ArrayType::WavelengthArray)
            .unwrap();
        assert_eq!(entry.sorting_rank, Some(1));

        let n = new_reader.len_wavelength_spectra();
        assert_eq!(n, 520);
        for spec in new_reader.iter_wavelength_spectra()? {
            let arrays = spec.raw_arrays().unwrap();
            assert!(arrays.has_array(&ArrayType::WavelengthArray));
        }
        let (state, failed) = new_reader.check_archive_integrity()?;
        assert!(
            state.unwrap(),
            "Overall validation status failed: {failed:?}"
        );
        assert!(
            failed.is_empty(),
            "Failed file list is not empty: {failed:?}"
        );
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_array_building_chunked() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));

        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut builder = MzPeakWriter::<io::Cursor<Vec<u8>>>::builder();
        builder = builder
            .chunked_encoding(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))
            .chromatogram_chunked_encoding(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))
            .sample_array_types_from_spectrum_source(&mut reader)
            .sample_array_types_from_chromatograms(reader.iter_chromatograms())
            .sample_array_types_for_peaks_from_spectrum_source(&mut reader)
            .null_zeros(true)
            .shuffle_mz(true);

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));
        writer.write_all_owned(reader.iter().map(|mut s| {
            if matches!(s.signal_continuity(), SignalContinuity::Profile)
                && s.ms_level() == 1
                && s.index() < 10
            {
                s.pick_peaks(3.0).unwrap();
            }
            s
        }))?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }
        writer.finish()?;
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        assert_eq!(reader.len(), new_reader.len());
        assert!(new_reader.metadata.peak_array_indices().is_some());
        for s in new_reader.metadata.spectrum_array_indices().iter() {
            if matches!(s.array_type, ArrayType::MZArray) {
                assert_eq!(s.sorting_rank, Some(1))
            }
        }
        reader.reset();
        new_reader.reset();
        for (a, b) in reader.iter().zip(new_reader.iter()) {
            assert_eq!(a.id(), b.id());
        }
        Ok(())
    }

    #[test_log::test]
    #[test_log(default_log_filter = "debug")]
    fn test_array_building_numpress() -> io::Result<()> {
        let mut buf = io::Cursor::new(Vec::<u8>::with_capacity(2usize.pow(16u32)));

        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let mut builder = MzPeakWriter::<fs::File>::builder();

        let spectrum_overrides = ArrayConversionHelper::new(false, true, false, true, true, false)
            .create_type_overrides(Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }));

        for (k, v) in spectrum_overrides.iter() {
            builder = builder
                .add_spectrum_array_mapping(k.clone(), v.clone())
                .add_spectrum_peak_array_mapping(k.clone(), v.clone())
        }

        builder = builder
            .shuffle_mz(true)
            .chunked_encoding(Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }))
            .chromatogram_chunked_encoding(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }))
            .sample_array_types_from_spectrum_source(&mut reader)
            .sample_array_types_from_chromatograms(reader.iter_chromatograms());

        let mut writer = builder.build(&mut buf, true);
        writer.copy_metadata_from(&reader);
        let overrides = writer.spectrum_data_buffers.overrides();
        assert!(overrides.iter().any(|(_, v)| {
            v.buffer_priority
                .is_some_and(|v| matches!(v, BufferPriority::Primary))
        }));

        let peak_overrides = writer
            .get_or_create_spectrum_peak_writer()
            .unwrap()
            .buffers()
            .overrides();
        eprintln!("{peak_overrides:?}");

        assert!(
            writer
                .spectrum_data_buffers
                .fields()
                .iter()
                .any(|f| f.name() == "mz_chunk_values")
        );
        assert!(
            writer
                .spectrum_data_buffers
                .fields()
                .iter()
                .any(|f| f.name() == "mz_numpress_linear_bytes")
        );
        assert!(
            writer
                .spectrum_data_buffers
                .fields()
                .iter()
                .any(|f| f.name() == "intensity_numpress_slof_bytes")
        );

        writer.write_all_owned(reader.iter())?;
        for chrom in reader.iter_chromatograms() {
            writer.write_chromatogram(&chrom)?;
        }
        drop(writer);

        let mut new_reader = MzPeakReader::from_buf(buf.into_inner().into())?;
        let array_indices = new_reader.metadata.spectrum_array_indices();
        for arr in array_indices.iter() {
            if arr.path.ends_with("mz_numpress_linear_bytes") {
                assert!(matches!(arr.buffer_format, BufferFormat::ChunkTransform));
            } else if arr.path.ends_with("intensity_numpress_slof_bytes") {
                assert!(matches!(arr.buffer_format, BufferFormat::ChunkTransform));
            } else if arr.path.ends_with("mz_chunk_values") {
                assert!(matches!(arr.buffer_format, BufferFormat::Chunk));
                assert_eq!(arr.sorting_rank, Some(1))
            }
        }
        assert_eq!(reader.len(), new_reader.len());
        reader.reset();
        new_reader.reset();
        for (a, b) in reader.iter().zip(new_reader.iter()) {
            assert_eq!(a.id(), b.id());
        }
        Ok(())
    }
}
