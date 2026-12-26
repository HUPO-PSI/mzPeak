use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayRef, AsArray, RecordBatch, StructArray, new_null_array},
    datatypes::{DataType, Field, FieldRef, Fields, Schema, SchemaRef, UInt64Type},
};
use mzdata::{params::Unit, prelude::BuildArrayMapFrom, spectrum::ArrayType};

use crate::{
    BufferContext, BufferName, ToMzPeakDataSeries, buffer_descriptors::{BufferOverrideTable, BufferPriority, BufferTransform}, chunk_series::{ArrowArrayChunk, ChunkingStrategy}, filter::{drop_where_column_is_zero_run_arrays, nullify_at_zero_pair_arrays}, grid::{GridEncoding, GridPolicy, GridPolicyTable}, peak_series::{
        ArrayIndex, ArrayIndexEntry, BufferFormat, INTENSITY_ARRAY, MZ_ARRAY, TIME_ARRAY, WAVELENGTH_ARRAY,
    }, spectrum::AuxiliaryArray,
};

pub trait ArrayBufferWriter {
    /// Whether the buffer describes a spectrum or chromatogram
    fn buffer_context(&self) -> BufferContext;
    /// The Arrow schema this buffer is embedded in
    fn schema(&self) -> &SchemaRef;
    /// The individual fields in this buffer's schema
    fn fields(&self) -> &Fields;
    /// The name of the prefix in the schema for these fields
    fn prefix(&self) -> &str;

    /// Whether or not to write a separate time series for each entry
    fn include_time(&self) -> bool;

    /// The path in the schema to reach the spectrum index column
    fn index_path(&self) -> String {
        format!("{}.{}", self.prefix(), self.buffer_context().index_name())
    }

    /// Add the provided `arrays` belonging to `fields` to the buffer
    fn add_arrays(
        &mut self,
        fields: Fields,
        arrays: Vec<ArrayRef>,
        size: usize,
        is_profile: bool,
    ) -> usize;

    /// Whether or not to use a gapped sparse encoding, filling zero-intensity points with nulls left
    /// after zero intensity runs were dropped ([`ArrayBufferWriter::drop_zero_intensity`]).
    fn nullify_zero_intensity(&self) -> bool;

    /// Whether or not to drop runs of zero-intensity points from profile data, leaving only one zero-intensity
    /// point flanking the gaps.
    fn drop_zero_intensity(&self) -> bool;

    /// Add a peak list to the buffer.
    ///
    /// This might call [`ArrayBufferWriter::add_arrays`].
    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize);

    /// The number of distinct blocks of data points buffered
    fn num_chunks(&self) -> usize;

    /// Drain the internal buffers into a sequence of [`RecordBatch`]
    fn drain(&mut self) -> impl Iterator<Item = RecordBatch>;

    /// Convert a flat [`RecordBatch`] to a nested [`RecordBatch`] under `prefix`
    /// and fill any missing top-level arrays in `schema` with null arrays.
    fn promote_record_batch_to_struct(
        prefix: &str,
        batch: RecordBatch,
        schema: SchemaRef,
    ) -> RecordBatch {
        let num_rows = batch.num_rows();
        let batch_schema = batch.schema();
        let mut batch = Some(batch);
        let mut arrays = Vec::with_capacity(schema.fields().len());

        /*
        Search the host schema for this buffer's prefix, and fill in those arrays with
        the incoming batch of data. Otherwise fill those rows with nulls. In the simplest
        case, those branches do not exist.

        NB: When things are really messed up, this can lead to misleading error messages
        implying that the prefix is missing from the batch's schema. This is where the
        prefix is *added* to the incoming data! In that case, it's usually that the arrays
        are in a different order.
        */
        for f in schema.fields().iter() {
            if f.name() == prefix {
                if let Some(mut batch) = batch.take() {
                    let mut columns = Vec::with_capacity(batch.num_columns());
                    if let DataType::Struct(fields_of) = f.data_type() {
                        for col in fields_of.iter() {
                            if let Some(col) = batch.column_by_name(col.name()).cloned() {
                                columns.push(col);
                            } else {
                                log::trace!(
                                    "{col:?} was not found in the schema, populating with {num_rows} nulls"
                                );
                                columns
                                    .push(arrow::array::new_null_array(col.data_type(), num_rows));
                            }
                        }
                        batch =
                            RecordBatch::try_new(Arc::new(Schema::new(fields_of.clone())), columns)
                                .unwrap();
                    }
                    let x = Arc::new(StructArray::from(batch));
                    arrays.push(x as ArrayRef);
                }
            } else {
                arrays.push(new_null_array(f.data_type(), num_rows));
            }
        }
        RecordBatch::try_new(schema.clone(), arrays).unwrap_or_else(|e| {

            // Try to explain why the schema failed to be projected onto the arrays:
            match schema.field_with_name(prefix) {
                // We found the prefix data type, so we can show
                Ok(subset) => {
                    if let DataType::Struct(fields) = subset.data_type() {
                        let expected = Schema::new(fields.clone());
                        log::error!("Expected: {expected:#?}");
                        log::error!("Received: {:#?}", batch_schema);
                    } else {
                        log::error!("Expected data type is malformed: {prefix} => {subset:?}, expected struct/group")
                    }
                }
                Err(e2) => {
                    log::error!("Expected data type is malformed: {prefix} not found: {e2}")
                }
            }
            panic!("Failed to convert arrays to record batch: {e:#?}");
        })
    }

    /// Get the override table to control how array data types should be mapped to [`BufferName`]
    fn overrides(&self) -> &BufferOverrideTable;

    fn series_index_array_entry(&self) -> ArrayIndexEntry {
        ArrayIndexEntry::new(
            self.buffer_context(),
            self.index_path().to_string(),
            self.buffer_context().index_name().to_string(),
            DataType::Int64,
            ArrayType::IndexArray,
            Unit::Unknown,
            BufferFormat::Index,
            None,
            None,
            Some(BufferPriority::Primary),
            Some(0))
    }

    fn series_time_array_entry(&self) -> ArrayIndexEntry {
        ArrayIndexEntry::new(
            self.buffer_context(),
            format!("{}.{}", self.prefix(), self.buffer_context().time_name()),
            self.buffer_context().time_name().to_string(),
            DataType::Float64,
            ArrayType::TimeArray,
            Unit::Minute,
            BufferFormat::Index,
            None,
            None,
            Some(BufferPriority::Primary),
            None)
    }

    /// Convert the registered set of [`BufferName`] embedded in the Arrow schema.
    ///
    /// If the column doesn't have any Arrow metadata, it will not be tracked.
    fn as_array_index(&self) -> ArrayIndex {
        let mut array_index: ArrayIndex =
            ArrayIndex::new(self.prefix().to_string(), HashMap::new());
        array_index.push(self.series_index_array_entry());
        if self.include_time() {
            array_index.push(self.series_time_array_entry());
        }
        if let Ok(sub) = self.schema().field_with_name(self.prefix()).cloned() {
            if let DataType::Struct(fields) = sub.data_type() {
                for f in fields.iter() {
                    if let Some(buffer_name) =
                        BufferName::from_field(self.buffer_context(), f.clone())
                    {
                        let aie = ArrayIndexEntry::from_buffer_name(
                            self.prefix().to_string(),
                            buffer_name,
                            Some(f),
                        );
                        array_index.push(aie);
                    }
                }
            }
        }
        if log::log_enabled!(log::Level::Trace) {
            log::trace!(
                "{} array indices: {}",
                self.buffer_context(),
                array_index.to_json()
            );
        }
        array_index
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>>;

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>>;

    fn set_current_grid_for(&mut self, array_type: ArrayType, grid: Option<GridEncoding>) -> bool {
        if let Some(m) = self.grid_policies_mut() {
            if let Some(policy) = m.get_mut(&array_type) {
                policy.set_current_grid(grid);
                return true;
            }
        }
        return false;
    }

    fn clear_current_grids(&mut self) {
        if let Some(policies) = self.grid_policies_mut() {
            policies.iter_mut().for_each(|(_, p)| p.current_grid = None);
        }
    }

    fn point_count(&self) -> u64;
    fn point_count_mut(&mut self) -> &mut u64;
}

/// A data buffer for the `point layout`
#[derive(Debug)]
pub struct PointBuffers {
    /// The materialized columns
    peak_array_fields: Fields,
    buffer_context: BufferContext,
    /// The complete schema for this table
    schema: SchemaRef,
    /// The name of the top-level node for this group
    prefix: String,
    /// Field name to chunks of array data for each column
    array_chunks: HashMap<String, Vec<ArrayRef>>,
    overrides: BufferOverrideTable,
    null_zeros: bool,
    include_time: bool,
    point_count: u64,
    nullable_targets: Vec<usize>,
    drop_zero_columns: Vec<usize>,
}

impl PointBuffers {
    pub fn len(&self) -> usize {
        self.array_chunks
            .values()
            .map(|v| v.iter().map(|s| s.len()).sum::<usize>())
            .max()
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.array_chunks.values().all(|v| v.is_empty())
    }

    pub fn num_chunks(&self) -> usize {
        self.array_chunks
            .values()
            .map(|v| v.len())
            .next()
            .unwrap_or_default()
    }

    pub fn promote_batch(&self, batch: RecordBatch, schema: SchemaRef) -> RecordBatch {
        let num_rows = batch.num_rows();
        let mut batch = Some(batch);
        let mut arrays = Vec::with_capacity(schema.fields().len());
        for f in schema.fields().iter() {
            if f.name() == self.prefix.as_str() {
                if let Some(batch) = batch.take() {
                    let x = Arc::new(StructArray::from(batch));
                    arrays.push(x as ArrayRef);
                }
            } else {
                arrays.push(new_null_array(f.data_type(), num_rows));
            }
        }

        RecordBatch::try_new(schema, arrays).unwrap()
    }

    pub fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        let n_pts = peaks.len();
        self.point_count += n_pts as u64;
        let (fields, chunks) = T::to_arrays(series_index, series_time, peaks, &self.overrides);
        let mut visited = HashSet::new();
        for (f, arr) in fields.iter().zip(chunks.into_iter()) {
            let name = BufferName::from_field(self.buffer_context, f.clone())
                .map(|b| b.to_string())
                .unwrap_or(f.name().to_string());
            self.array_chunks
                .get_mut(&name)
                .unwrap_or_else(|| panic!("Unexpected field {f:?}"))
                .push(arr);
            visited.insert(name);
        }

        for (f, chunk) in self.array_chunks.iter_mut() {
            if !visited.contains(f) {
                if let Some(t) = chunk.first().map(|a| a.data_type()).or_else(|| {
                    self.peak_array_fields
                        .iter()
                        .find(|a| a.name() == f)
                        .map(|a| a.data_type())
                }) {
                    chunk.push(new_null_array(t, n_pts));
                }
            }
        }
        (Vec::new(), n_pts)
    }

    pub fn add_arrays(
        &mut self,
        fields: Fields,
        mut arrays: Vec<ArrayRef>,
        _size: usize,
        is_profile: bool,
    ) -> usize {
        let mut drop_index = None;
        if is_profile && self.drop_zero_intensity() {
            for i in self.drop_zero_columns.iter() {
                let drop_at = &self.fields()[*i];
                if let Some((j, _)) = fields.find(drop_at.name()) {
                    drop_index = Some(j);
                }
            }
            if let Some(j) = drop_index {
                arrays = drop_where_column_is_zero_run_arrays(&arrays, j).unwrap();
                if self.null_zeros {
                    let mut null_at_indices = Vec::new();
                    for i in self.nullable_targets.iter() {
                        let null_at = &self.fields()[*i];
                        if let Some((j, _)) = fields.find(null_at.name()) {
                            null_at_indices.push(j);
                        }
                    }
                    arrays = nullify_at_zero_pair_arrays(arrays, j, &null_at_indices).unwrap();
                }
            }
        }

        let index_of_insertion = arrays
            .first()
            .and_then(|arr| arr.as_primitive::<UInt64Type>().iter().next()?);
        let n = arrays.iter().map(|v| v.len()).next().unwrap_or_default();

        let mut visited = HashSet::new();
        for (f, arr) in fields.iter().zip(arrays) {
            if arr.len() != n {
                log::error!("{} is length {}, expected {n}", f.name(), arr.len());
            }
            self.array_chunks
                .get_mut(f.name())
                .unwrap_or_else(|| {
                    panic!("Unexpected field {f:?}\nfor\n{:#?}", self.peak_array_fields)
                })
                .push(arr);
            visited.insert(f.name());
        }

        let mut filled = 0;
        for (f, chunk) in self.array_chunks.iter_mut() {
            if !visited.contains(&f) {
                if let Some(t) = chunk.first().map(|a| a.data_type()).or_else(|| {
                    self.peak_array_fields
                        .iter()
                        .find(|a| a.name() == f)
                        .map(|a| a.data_type())
                }) {
                    filled += 1;
                    chunk.push(new_null_array(t, n));
                } else {
                    log::error!("Failed to store a value for {f}");
                }
            }
        }
        if filled > 0 {
            log::trace!("Filled {filled} columns with nulls for {index_of_insertion:?}");
        }
        self.point_count += n as u64;
        n
    }

    pub fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        let n_chunks = self.num_chunks();
        let mut chunks: Vec<Vec<ArrayRef>> = Vec::with_capacity(n_chunks);
        chunks.resize(n_chunks, Vec::new());
        for f in self.peak_array_fields.iter() {
            let series = self.array_chunks.get_mut(f.name()).unwrap();
            for (chunk, container) in series.drain(..).zip(chunks.iter_mut()) {
                container.push(chunk);
            }
        }

        let schema = SchemaRef::new(Schema::new(self.peak_array_fields.clone()));

        chunks
            .into_iter()
            .map(move |arrs| {
                let k = arrs.iter().map(|v| v.len()).max().unwrap_or_default();
                for (i, arr) in arrs.iter().enumerate() {
                    if arr.len() != k {
                        let j = arrs.get(0).and_then(|v| v.as_primitive::<UInt64Type>().iter().flatten().next());
                        log::error!("index={j:?} Array {i}/{} is of length {}, expected {k}", arrs.len(), arr.len());
                    }
                }
                let batch = RecordBatch::try_new(schema.clone(), arrs.clone()).unwrap_or_else(|e| {
                    let fields: Vec<_> = arrs.iter().map(|f| f.data_type()).collect();
                    panic!("Failed to convert peak buffers to record batch: {e}\n{fields:#?}\n{schema:#?}")
                });
                batch
            })
            .map(|batch| self.promote_batch(batch, self.schema.clone()))
    }
}

impl ArrayBufferWriter for PointBuffers {
    fn buffer_context(&self) -> BufferContext {
        self.buffer_context
    }

    fn include_time(&self) -> bool {
        self.include_time
    }

    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    #[inline(always)]
    fn fields(&self) -> &Fields {
        &self.peak_array_fields
    }

    #[inline(always)]
    fn add_arrays(
        &mut self,
        fields: Fields,
        arrays: Vec<ArrayRef>,
        size: usize,
        is_profile: bool,
    ) -> usize {
        self.add_arrays(fields, arrays, size, is_profile)
    }

    #[inline(always)]
    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        self.add(series_index, series_time, peaks)
    }

    fn num_chunks(&self) -> usize {
        self.num_chunks()
    }

    fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        self.drain()
    }

    fn prefix(&self) -> &str {
        &self.prefix
    }

    fn overrides(&self) -> &BufferOverrideTable {
        &self.overrides
    }

    fn nullify_zero_intensity(&self) -> bool {
        self.null_zeros
    }

    fn drop_zero_intensity(&self) -> bool {
        !self.drop_zero_columns.is_empty()
    }

    fn point_count(&self) -> u64 {
        self.point_count
    }

    fn point_count_mut(&mut self) -> &mut u64 {
        &mut self.point_count
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>> {
        None
    }

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>> {
        None
    }
}

/// A data buffer for the `chunked layout`
#[derive(Debug)]
pub struct ChunkBuffers {
    chunk_array_fields: Fields,
    buffer_context: BufferContext,
    schema: SchemaRef,
    prefix: String,
    chunk_buffer: Vec<StructArray>,
    overrides: BufferOverrideTable,
    /// Currently not used. This requires supporting changes in [`ArrowArrayChunk`](crate::chunk_series::ArrowArrayChunk).
    drop_zero_column: Option<Vec<String>>,
    null_zeros: bool,
    is_profile_buffer: Vec<bool>,
    include_time: bool,
    chunking_strategy: ChunkingStrategy,
    point_count: u64,
    grid_policies: HashMap<ArrayType, GridPolicy>,
}

impl ChunkBuffers {
    pub fn new(
        chunk_array_fields: Fields,
        buffer_context: BufferContext,
        schema: SchemaRef,
        prefix: String,
        chunks: Vec<StructArray>,
        overrides: BufferOverrideTable,
        drop_zero_column: Option<Vec<String>>,
        null_zeros: bool,
        is_profile_buffer: Vec<bool>,
        include_time: bool,
        chunking_strategy: ChunkingStrategy,
        grid_policies: HashMap<ArrayType, GridPolicy>,
    ) -> Self {
        Self {
            chunk_array_fields,
            buffer_context,
            schema,
            prefix,
            chunk_buffer: chunks,
            overrides,
            drop_zero_column,
            null_zeros,
            is_profile_buffer,
            include_time,
            chunking_strategy,
            point_count: 0,
            grid_policies,
        }
    }

    pub fn len(&self) -> usize {
        self.chunk_buffer.iter().map(|c| c.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.chunk_buffer.is_empty()
    }
}

impl ArrayBufferWriter for ChunkBuffers {
    fn buffer_context(&self) -> BufferContext {
        self.buffer_context
    }

    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn fields(&self) -> &Fields {
        &self.chunk_array_fields
    }

    fn add_arrays(
        &mut self,
        fields: Fields,
        arrays: Vec<ArrayRef>,
        size: usize,
        is_profile: bool,
    ) -> usize {
        self.chunk_buffer
            .push(StructArray::new(fields, arrays, None));
        self.is_profile_buffer.push(is_profile);
        self.point_count += size as u64;
        size
    }

    fn num_chunks(&self) -> usize {
        self.chunk_buffer.len()
    }

    /// Adds a peak list to the buffer
    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        self.is_profile_buffer.push(false);
        let arrays = BuildArrayMapFrom::as_arrays(peaks);
        let (chunks, aux, n_pts) = ArrowArrayChunk::build(
            series_index,
            series_time,
            BufferContext::Spectrum,
            &arrays,
            &self.chunking_strategy,
            self.overrides(),
            self.drop_zero_intensity(),
            self.nullify_zero_intensity(),
            self.fields(),
            self.grid_policies(),
        )
        .unwrap();
        if let Some(chunks) = chunks {
            let (fields, arrays, _) = chunks.into_parts();
            self.add_arrays(fields, arrays, peaks.len(), false);
        }
        assert_eq!(peaks.len(), n_pts);
        (aux, n_pts)
    }

    fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        let prefix = self.prefix().to_string();
        let schema = self.schema.clone();
        self.chunk_buffer.drain(..).map(move |batch| {
            let batch = RecordBatch::from(batch);
            Self::promote_record_batch_to_struct(&prefix, batch, schema.clone())
        })
    }

    fn prefix(&self) -> &str {
        &self.prefix
    }

    fn overrides(&self) -> &BufferOverrideTable {
        &self.overrides
    }

    fn nullify_zero_intensity(&self) -> bool {
        self.null_zeros
    }

    fn drop_zero_intensity(&self) -> bool {
        self.drop_zero_column.is_some()
    }

    fn include_time(&self) -> bool {
        self.include_time
    }

    fn point_count(&self) -> u64 {
        self.point_count
    }

    fn point_count_mut(&mut self) -> &mut u64 {
        &mut self.point_count
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>> {
        Some(&self.grid_policies)
    }

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>> {
        Some(&mut self.grid_policies)
    }
}

/// An abstraction over [`ArrayBufferWriter`] types
#[derive(Debug)]
pub enum ArrayBufferWriterVariants {
    /// This writer uses the `chunked` layout
    ChunkBuffers(ChunkBuffers),
    /// This writer uses the `point` layout
    PointBuffers(PointBuffers),
}

impl ArrayBufferWriterVariants {
    pub fn len(&self) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.len(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.is_empty(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.is_empty(),
        }
    }

    pub fn chunking_strategy(&self) -> Option<&ChunkingStrategy> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                Some(&chunk_buffers.chunking_strategy)
            }
            ArrayBufferWriterVariants::PointBuffers(_) => None,
        }
    }
}

impl From<ChunkBuffers> for ArrayBufferWriterVariants {
    fn from(value: ChunkBuffers) -> Self {
        Self::ChunkBuffers(value)
    }
}

impl From<PointBuffers> for ArrayBufferWriterVariants {
    fn from(value: PointBuffers) -> Self {
        Self::PointBuffers(value)
    }
}

impl ArrayBufferWriter for ArrayBufferWriterVariants {
    fn buffer_context(&self) -> BufferContext {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.buffer_context()
            }
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => {
                array_buffers.buffer_context()
            }
        }
    }

    fn schema(&self) -> &SchemaRef {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.schema(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.schema(),
        }
    }

    fn fields(&self) -> &Fields {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.fields(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.fields(),
        }
    }

    fn prefix(&self) -> &str {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.prefix(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.prefix(),
        }
    }

    fn add<T: ToMzPeakDataSeries>(
        &mut self,
        series_index: u64,
        series_time: Option<f64>,
        peaks: &[T],
    ) -> (Vec<AuxiliaryArray>, usize) {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.add(series_index, series_time, peaks)
            }
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => {
                array_buffers.add(series_index, series_time, peaks)
            }
        }
    }

    fn add_arrays(
        &mut self,
        fields: Fields,
        arrays: Vec<ArrayRef>,
        size: usize,
        is_profile: bool,
    ) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.add_arrays(fields, arrays, size, is_profile)
            }
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => {
                array_buffers.add_arrays(fields, arrays, size, is_profile)
            }
        }
    }

    fn num_chunks(&self) -> usize {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.num_chunks(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.num_chunks(),
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = RecordBatch> {
        let chunks: Vec<_> = match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.drain().collect(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.drain().collect(),
        };
        log::trace!("Draining {} chunks", chunks.len());
        chunks.into_iter()
    }

    fn overrides(&self) -> &BufferOverrideTable {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.overrides(),
            ArrayBufferWriterVariants::PointBuffers(array_buffers) => array_buffers.overrides(),
        }
    }

    fn nullify_zero_intensity(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.nullify_zero_intensity()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.nullify_zero_intensity()
            }
        }
    }

    fn drop_zero_intensity(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.drop_zero_intensity()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.drop_zero_intensity()
            }
        }
    }

    fn include_time(&self) -> bool {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.include_time(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.include_time(),
        }
    }

    fn point_count(&self) -> u64 {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.point_count(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.point_count(),
        }
    }

    fn point_count_mut(&mut self) -> &mut u64 {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.point_count_mut()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.point_count_mut()
            }
        }
    }

    fn grid_policies(&self) -> Option<&HashMap<ArrayType, GridPolicy>> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => chunk_buffers.grid_policies(),
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => point_buffers.grid_policies(),
        }
    }

    fn grid_policies_mut(&mut self) -> Option<&mut HashMap<ArrayType, GridPolicy>> {
        match self {
            ArrayBufferWriterVariants::ChunkBuffers(chunk_buffers) => {
                chunk_buffers.grid_policies_mut()
            }
            ArrayBufferWriterVariants::PointBuffers(point_buffers) => {
                point_buffers.grid_policies_mut()
            }
        }
    }
}

/// A builder for [`ArrayBufferWriter`] types.
#[derive(Debug)]
pub struct ArrayBuffersBuilder {
    prefix: String,
    array_fields: Vec<FieldRef>,
    overrides: BufferOverrideTable,
    null_zeros: bool,
    include_time: bool,
    buffer_context: BufferContext,
    chunking_strategy: Option<ChunkingStrategy>,
    grid_policies: Option<GridPolicyTable>,
}

/// The builder will default to the `point` layout
impl Default for ArrayBuffersBuilder {
    fn default() -> Self {
        Self {
            prefix: "point".to_string(),
            array_fields: Default::default(),
            overrides: BufferOverrideTable::default(),
            null_zeros: false,
            include_time: false,
            buffer_context: BufferContext::Spectrum,
            chunking_strategy: None,
            grid_policies: None,
        }
    }
}

impl ArrayBuffersBuilder {
    /// Set the prefix for the data structure, all other arrays will be nested under a group/struct
    /// with this name.
    pub fn prefix(mut self, value: impl ToString) -> Self {
        self.prefix = value.to_string();
        self
    }

    /// Get the list of [`ArrayType`] that have been mapped to [`Field`] in this builder
    pub fn covered_array_types(&self) -> Vec<ArrayType> {
        self.array_fields
            .iter()
            .flat_map(|f| BufferName::from_field(self.buffer_context, f.clone()))
            .map(|v| v.array_type)
            .collect()
    }

    /// Set the [`BufferContext`] that this will build arrays for
    pub fn with_context(mut self, value: BufferContext) -> Self {
        self.buffer_context = value;
        self
    }

    fn deduplicate_fields(&mut self) {
        let mut acc = Vec::new();
        for f in self.array_fields.iter() {
            if !acc.iter().any(|(a, _)| *a == f.name()) {
                acc.push((f.name(), f.clone()));
            }
        }
        self.array_fields = acc.into_iter().map(|v| v.1).collect();
    }

    fn apply_overrides(&mut self) {
        self.deduplicate_fields();
        for (k, v) in self.overrides.iter() {
            let f = k.to_field();
            if f == v.to_field() {
                continue;
            }
            // Matching on name here probably isn't the best solution
            if let Some(i) = self.array_fields.iter().position(|p| p.name() == f.name()) {
                if let Some(name_in) =
                    BufferName::from_field(self.buffer_context, self.array_fields[i].clone())
                {
                    if name_in.buffer_format == k.buffer_format
                        && name_in.buffer_format == v.buffer_format
                    {
                        log::debug!(
                            "Replacing {:?} from {f:?} with {:?}",
                            self.array_fields[i],
                            v.to_field()
                        );
                        self.array_fields[i] = v.to_field();
                    }
                }
            }
        }
        self.deduplicate_fields();
    }

    pub fn chunking_strategy(mut self, chunking_strategy: Option<ChunkingStrategy>) -> Self {
        let no_change = self.chunking_strategy == chunking_strategy;
        let previous = self.chunking_strategy;
        self.chunking_strategy = chunking_strategy;
        if !no_change && !self.array_fields.is_empty() {
            log::warn!("Chunking strategy changed, invalidating previous array fields");
            log::debug!(
                "Chunking strategy changed from {previous:?}, invalidating previous array fields to {:?}",
                self.chunking_strategy
            );
            self.array_fields.clear();
        }
        self
    }

    /// Register an new rule mapping from one [`BufferName`]-like to another [`BufferName`]-like
    /// when later writing arrays
    pub fn add_mapping(mut self, from: impl Into<BufferName>, to: impl Into<BufferName>) -> Self {
        let from = from.into();
        let to = to.into();
        if from.context != self.buffer_context || to.context != self.buffer_context {
            return self;
        }
        self.overrides.insert(from, to);
        self.apply_overrides();
        self
    }

    /// A convenience wrapper around [`Self::add_mapping`] to add an iterator of mappings
    pub fn extend_mappings(
        mut self,
        iter: impl Iterator<Item = (BufferName, BufferName)>,
    ) -> Self {
        for (k, v) in iter {
            self = self.add_mapping(k, v);
        }
        self
    }

    /// Get a copy of the set of registered array mapping rules
    pub fn array_mappings(&self) -> BufferOverrideTable {
        self.overrides.clone()
    }

    /// Get the current set of [`arrow::datatypes::Field`] for the set of arrays to be written
    pub fn dtype(&self) -> DataType {
        DataType::Struct(self.array_fields.clone().into())
    }

    /// Register a new [`arrow::datatypes::FieldRef`] with the current schema
    pub fn add_field(mut self, field: FieldRef) -> Self {
        if !self.array_fields.iter().any(|f| f.name() == field.name()) {
            log::trace!("Keeping {field:?}");
            self.array_fields.push(field);
        }
        self.apply_overrides();
        self
    }

    pub fn fields_empty(&self) -> bool {
        self.array_fields.is_empty()
    }

    /// Set the grid policies for this array writer
    pub fn grid_policies(mut self, policies: GridPolicyTable) -> Self {
        let _ = self.grid_policies.insert(policies);
        self
    }

    /// Borrow the grid policy table to make configuration decisions with
    pub fn grid_policies_ref(&self) -> Option<&GridPolicyTable> {
        self.grid_policies.as_ref()
    }

    pub(crate) fn add_default_fields_for_context(mut self, buffer_context: BufferContext) -> Self {
        self = match buffer_context {
            BufferContext::Spectrum => self
                .add_field(buffer_context.index_field())
                .add_field(MZ_ARRAY.to_field())
                .add_field(INTENSITY_ARRAY.to_field()),
            BufferContext::Chromatogram => self
                .add_field(buffer_context.index_field())
                .add_field(TIME_ARRAY.to_field())
                .add_field(INTENSITY_ARRAY.to_field()),
            BufferContext::WavelengthSpectrum => self
                .add_field(buffer_context.index_field())
                .add_field(WAVELENGTH_ARRAY.to_field())
                .add_field(
                    INTENSITY_ARRAY
                        .clone()
                        .with_context(BufferContext::WavelengthSpectrum)
                        .to_field(),
                ),
        };
        self
    }

    /// Register all the fields of `T` as given by [`ToMzPeakDataSeries::to_fields`]
    /// with the current schema.
    ///
    /// See [`Self::add_field`]
    pub fn add_peak_type<T: ToMzPeakDataSeries>(mut self) -> Self {
        for f in T::to_fields().iter().cloned() {
            self = self.add_field(f);
        }
        self
    }

    /// Canonicalize the order of array fields
    pub fn canonicalize_field_order(&mut self) {
        self.array_fields.sort_by(|a, b| {
            if BufferContext::is_index_name(a.name()) {
                return Ordering::Less;
            }
            if BufferContext::is_index_name(b.name()) {
                return Ordering::Greater;
            }
            let a_name = BufferName::from_field(BufferContext::Spectrum, a.clone());
            let b_name = BufferName::from_field(BufferContext::Spectrum, b.clone());
            match (a_name, b_name) {
                (Some(a), Some(b)) => a.partial_cmp(&b).unwrap(),
                (Some(_), _) => Ordering::Less,
                (_, Some(_)) => Ordering::Greater,
                (_, _) => a.name().cmp(b.name()),
            }
        });
    }

    fn mark_primary_arrays(&mut self) -> Vec<BufferName> {
        let mut seen = HashSet::new();
        let mut has_priority = Vec::new();
        for f in self.array_fields.iter_mut() {
            if let Some(mut buff) = BufferName::from_field(self.buffer_context, f.clone()) {
                if !seen.contains(&(buff.array_type.clone(), buff.buffer_format)) {
                    seen.insert((buff.array_type.clone(), buff.buffer_format));
                    log::debug!("Setting {buff} {buff:?} to be primary");
                    buff = buff.with_priority(Some(BufferPriority::Primary));
                    has_priority.push(buff.clone());
                    *f = Arc::new(
                        f.as_ref()
                            .clone()
                            .with_metadata(buff.as_field_metadata())
                            .with_name(buff.to_string()),
                    );
                }
            }
        }
        has_priority
    }

    /// Store zero intensity points as nulls in the intensity and coordinate domain
    pub fn null_zeros(mut self, null_zeros: bool) -> Self {
        self.null_zeros = null_zeros;
        self
    }

    /// Add a column to the data file holding the entity's time in addition to the index
    pub fn include_time(mut self, include_time: bool) -> Self {
        self.include_time = include_time;
        self
    }

    /// Inject zero null marking transform post-array schema inference because it complicates hash matching buffer names.
    ///
    /// This special case will be handled by [`ArrowArrayChunk`](crate::chunk_series::ArrowArrayChunk) which is sensitive
    /// to the schema itself. The point layout managed by [`PointBuffers`] doesn't check [`BufferName`] mapping as strictly
    /// and needs no special treatment.
    fn apply_null_zero_transform_modifier(&mut self) {
        if self.null_zeros {
            for f in self.array_fields.iter_mut() {
                if let Some(mut name) = BufferName::from_field(self.buffer_context, f.clone()) {
                    match self.buffer_context {
                        BufferContext::Spectrum => match name.array_type {
                            ArrayType::MZArray => {
                                if name.transform.is_none() {
                                    let new_name = name
                                        .clone()
                                        .with_transform(Some(BufferTransform::NullInterpolate));
                                    self.overrides.insert(name.clone(), new_name.clone());
                                    let to_replace: Vec<_> = self
                                        .overrides
                                        .iter()
                                        .filter_map(|(k, v)| {
                                            (k.array_type == ArrayType::MZArray)
                                                .then(|| (k.clone(), v.clone()))
                                        })
                                        .collect();
                                    for (k, v) in to_replace {
                                        self.overrides.insert(
                                            k.clone(),
                                            v.clone().with_transform(Some(
                                                BufferTransform::NullInterpolate,
                                            )),
                                        );
                                    }
                                    name = new_name;
                                }
                            }
                            ArrayType::IntensityArray => {
                                if name.transform.is_none() {
                                    let new_name = name
                                        .clone()
                                        .with_transform(Some(BufferTransform::NullZero));
                                    self.overrides.insert(name.clone(), new_name.clone());
                                    let to_replace: Vec<_> = self
                                        .overrides
                                        .iter()
                                        .filter_map(|(k, v)| {
                                            (k.array_type == ArrayType::IntensityArray)
                                                .then(|| (k.clone(), v.clone()))
                                        })
                                        .collect();
                                    for (k, v) in to_replace {
                                        self.overrides.insert(
                                            k.clone(),
                                            v.clone()
                                                .with_transform(Some(BufferTransform::NullZero)),
                                        );
                                    }
                                    name = new_name;
                                }
                            }
                            _ => {}
                        },
                        BufferContext::Chromatogram => match name.array_type {
                            _ => {}
                        },
                        BufferContext::WavelengthSpectrum => match name.array_type {
                            _ => {}
                        },
                    }
                    *f = name.update_field(f.clone());
                }
            }
        }
    }

    pub fn use_chunked_encoding(&self) -> Option<&ChunkingStrategy> {
        self.chunking_strategy.as_ref()
    }

    /// Build a [`ChunkBuffer`], configuring the underlying schema
    pub fn build_chunked(
        mut self,
        schema: SchemaRef,
        buffer_context: BufferContext,
        mask_zero_intensity_runs: bool,
    ) -> ChunkBuffers {
        if self.fields_empty() {
            self = self.add_default_fields_for_context(buffer_context);
        }
        if self.include_time {
            self = self.add_time_field(buffer_context);
        }
        if self.chunking_strategy.is_none() {
            panic!("Requested chunked format, but no chunking strategy given!");
        }
        self.canonicalize_field_order();
        let primaries = self.mark_primary_arrays();
        self.overrides.propagate_priorities(&primaries);
        let mut fields: Vec<FieldRef> = schema.fields().iter().cloned().collect();
        self.prefix = "chunk".to_string();
        if self.null_zeros {
            self.apply_null_zero_transform_modifier()
        };
        fields.push(Field::new(self.prefix.clone(), self.dtype(), true).into());
        let schema = Arc::new(Schema::new_with_metadata(
            fields.clone(),
            schema.metadata().clone(),
        ));
        let drop_zero_column = if mask_zero_intensity_runs {
            Some(
                fields
                    .iter()
                    .filter(|c| c.name().starts_with("_intensity"))
                    .map(|s| s.to_string())
                    .collect(),
            )
        } else {
            None
        };
        ChunkBuffers::new(
            self.array_fields.clone().into(),
            buffer_context,
            schema,
            self.prefix.clone(),
            Vec::new(),
            self.overrides.clone(),
            drop_zero_column,
            self.null_zeros,
            Vec::new(),
            self.include_time,
            self.chunking_strategy.unwrap(),
            self.grid_policies.unwrap_or_default(),
        )
    }

    fn add_time_field(mut self, buffer_context: BufferContext) -> Self {
        self = self.add_field(buffer_context.time_field());
        self
    }

    /// Build a [`PointBuffers`], configuring the underlying schema
    pub fn build(
        mut self,
        schema: SchemaRef,
        buffer_context: BufferContext,
        mask_zero_intensity_runs: bool,
    ) -> PointBuffers {
        if self.fields_empty() {
            self = self.add_default_fields_for_context(buffer_context);
        }
        if self.include_time {
            self = self.add_time_field(buffer_context);
        }
        self.canonicalize_field_order();
        let primaries = self.mark_primary_arrays();
        self.overrides.propagate_priorities(&primaries);
        let mut fields: Vec<FieldRef> = schema.fields().iter().cloned().collect();
        if self.null_zeros {
            self.apply_null_zero_transform_modifier()
        };
        fields.push(Field::new(self.prefix.clone(), self.dtype(), true).into());
        let mut buffers: HashMap<String, Vec<ArrayRef>> =
            HashMap::with_capacity(self.array_fields.len());
        let mut drop_zero_column = Vec::new();
        let mut nullable_targets = Vec::new();
        if self.null_zeros {
            for (i, f) in self.array_fields.iter().enumerate() {
                if let Some(buf) = BufferName::from_field(self.buffer_context, f.clone()) {
                    if buf.transform == Some(BufferTransform::NullInterpolate)
                        || buf.transform == Some(BufferTransform::NullZero)
                    {
                        nullable_targets.push(i)
                    }
                }
            }
        }
        let mut drop_zero_columns = Vec::new();
        for (i, f) in self.array_fields.iter().enumerate() {
            let name = f.name();
            if mask_zero_intensity_runs {
                if let Some(bufname) = BufferName::from_field(self.buffer_context, f.clone()) {
                    if matches!(bufname.array_type, ArrayType::IntensityArray) {
                        drop_zero_column.push(name.to_string());
                        drop_zero_columns.push(i);
                    }
                }
            }
            buffers.insert(name.to_string(), Vec::new());
        }

        PointBuffers {
            buffer_context,
            peak_array_fields: self.array_fields.clone().into(),
            schema: Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
            prefix: self.prefix.clone(),
            array_chunks: buffers,
            overrides: self.overrides.clone(),
            null_zeros: self.null_zeros,
            include_time: self.include_time,
            point_count: 0,
            nullable_targets,
            drop_zero_columns,
        }
    }

    pub fn view_array_fields(&self) -> &[Arc<Field>] {
        &self.array_fields
    }
}

#[cfg(test)]
mod test {
    use arrow::{
        array::{AsArray, Float32Array, Float64Array, UInt64Array},
        datatypes::Float64Type,
    };
    use mzdata::io::MZFileReader;
    use mzpeaks::CentroidPeak;
    use std::io::{self, prelude::*};

    use super::*;

    #[test_log::test]
    fn test_build() {
        let builder = ArrayBuffersBuilder::default();
        let mut builder = builder
            .prefix("point")
            .add_peak_type::<CentroidPeak>()
            .null_zeros(true)
            .build(Arc::new(Schema::empty()), BufferContext::Spectrum, true);

        let peaks = &[CentroidPeak::new(204.0719, 100.0, 0)];
        assert_eq!(builder.len(), 0);
        assert!(builder.is_empty());
        builder.add(0, None, peaks);
        assert_eq!(builder.len(), 1);
        assert_eq!(builder.array_chunks.len(), 3);
        for (_, v) in builder.array_chunks.iter() {
            assert_eq!(v.len(), 1);
            for vi in v.iter() {
                assert_eq!(vi.len(), 1);
            }
        }

        let batches: Vec<RecordBatch> = builder.drain().collect();
        assert_eq!(batches.len(), 1);
        let batch = batches[0].clone();
        let root = batch.column_by_name("point").unwrap();
        let root = root.as_struct();
        assert!(root.column_by_name("spectrum_index").is_some());
        assert!(root.column_by_name("mz").is_some());
        assert!(root.column_by_name("intensity").is_some());
        let arr = root.column_by_name("mz").unwrap();
        let arr = arr.as_primitive::<Float64Type>();
        let v = arr.value(0);
        assert_eq!(peaks[0].mz, v);
    }

    #[test_log::test]
    fn test_build_profile_null() -> io::Result<()> {
        let reader = io::BufReader::new(std::fs::File::open("test/data/sparse_large_gaps.txt")?);
        let mut mzs = Vec::new();
        let mut intensities = Vec::new();
        for line in reader.lines().flatten() {
            if let Some((a, b)) = line.split_once("\t") {
                mzs.push(a.parse::<f64>().unwrap());
                intensities.push(b.parse::<f32>().unwrap());
            }
        }

        let builder = ArrayBuffersBuilder::default();
        let mut builder = builder
            .prefix("point")
            .add_peak_type::<CentroidPeak>()
            .null_zeros(true)
            .build(Arc::new(Schema::empty()), BufferContext::Spectrum, true);

        let fields_of = vec![
            BufferContext::Spectrum.index_field(),
            builder.fields()[1].clone(),
            builder.fields()[2].clone(),
        ];
        let n = mzs.len();
        let indices =
            Arc::new(UInt64Array::from_iter_values(std::iter::repeat_n(0, n))) as ArrayRef;
        let mzs = Arc::new(Float64Array::from(mzs)) as ArrayRef;
        let intensities = Arc::new(Float32Array::from(intensities)) as ArrayRef;

        assert_eq!(builder.len(), 0);
        assert!(builder.is_empty());
        let m = builder.add_arrays(fields_of.into(), vec![indices, mzs, intensities], n, true);
        assert!(m < n);

        assert!(builder.len() > 1000);
        assert_eq!(builder.len(), m);

        let batches: Vec<RecordBatch> = builder.drain().collect();
        assert_eq!(batches.len(), 1);

        let batch = batches[0].clone();
        let root = batch.column_by_name("point").unwrap();
        let root = root.as_struct();
        assert!(root.column_by_name("spectrum_index").is_some());
        assert!(root.column_by_name("mz").is_some());
        assert!(root.column_by_name("intensity").is_some());

        let mz_array = root.column_by_name("mz").unwrap();
        assert_eq!(mz_array.len(), m);
        assert!(mz_array.null_count() > 0);

        let intensity_array = root.column_by_name("intensity").unwrap();
        assert_eq!(intensity_array.len(), m);
        assert!(intensity_array.null_count() > 0);

        Ok(())
    }

    #[test_log::test]
    fn test_build_chunked() -> std::io::Result<()> {
        let mut builder = ArrayBuffersBuilder::default();
        builder = builder
            .prefix("chunk")
            .null_zeros(true)
            .chunking_strategy(Some(ChunkingStrategy::Delta { chunk_size: 50.0 }));
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let fields = crate::writer::sample_array_types_from_spectrum_source(
            &mut reader,
            &builder.array_mappings(),
            builder.chunking_strategy.as_ref(),
            false,
            None,
        );
        for f in fields {
            builder = builder.add_field(f)
        }

        let mut builder =
            builder.build_chunked(Arc::new(Schema::empty()), BufferContext::Spectrum, true);

        let peaks = &[CentroidPeak::new(204.0719, 100.0, 0)];

        assert_eq!(builder.len(), 0);
        assert!(builder.is_empty());
        builder.add(0, None, peaks);
        assert_eq!(builder.chunk_buffer.len(), 1);

        let batches: Vec<RecordBatch> = builder.drain().collect();
        assert_eq!(batches.len(), 1);
        let batch = batches[0].clone();
        let root = batch.column_by_name("chunk").unwrap();
        let root = root.as_struct();
        assert!(root.column_by_name("spectrum_index").is_some());
        assert!(root.column_by_name("mz_chunk_start").is_some());
        assert!(root.column_by_name("mz_chunk_end").is_some());
        assert!(root.column_by_name("mz_chunk_values").is_some());
        assert!(root.column_by_name("intensity").is_some());
        let arr = root.column_by_name("mz_chunk_start").unwrap();
        let arr = arr.as_primitive::<Float64Type>();
        let v = arr.value(0);
        assert_eq!(peaks[0].mz, v);
        Ok(())
    }
}
