"""Reading the signal of several spectra must equal reading each of them alone."""

import inspect
import json
from itertools import combinations, product
from pathlib import Path
from types import SimpleNamespace

import numpy as np
import pandas as pd
import pyarrow as pa
import pytest
from mzpeak import MzPeakFile
from mzpeak.mz_reader import (
    MzPeakArrayDataReader,
    _BatchIterator,
    _ChunkBatchCleaner,
    _PointBatchCleaner,
)
from pyarrow import compute as pc
from pyarrow import parquet as pq

# Step between the tested slice starts. The first two files are slow to decode.
SAMPLES = {"small": 8, "small.chunked": 8, "small.numpress": 1, "has_uv": 1}
MAX_SPECTRA = 48


def assert_same(actual, expected, where: str = "result"):
    """Compare keys, dtypes and values recursively, ignoring the order of the keys."""
    if isinstance(expected, dict):
        assert isinstance(actual, dict), where
        assert actual.keys() == expected.keys(), where
        for key in expected:
            assert_same(actual[key], expected[key], f"{where}[{key!r}]")
    elif isinstance(expected, list):
        assert isinstance(actual, list), where
        assert len(actual) == len(expected), where
        for n, (a, b) in enumerate(zip(actual, expected)):
            assert_same(a, b, f"{where}[{n}]")
    elif isinstance(expected, np.ndarray):
        assert isinstance(actual, np.ndarray), where
        assert actual.dtype == expected.dtype, where
        np.testing.assert_array_equal(actual, expected, err_msg=where)
    elif pd.isna(expected):
        assert pd.isna(actual), where
    else:
        assert actual == expected, where


class Sample:
    """An open file with a cache of spectra that were read one at a time."""

    def __init__(self, name: str, prefer_peaks: bool):
        self.reader = MzPeakFile(Path(f"{name}.mzpeak"))
        self.reader.prefer_peaks = prefer_peaks
        self.step = SAMPLES[name]
        self.size = min(len(self.reader), MAX_SPECTRA)
        self._single = {}

    def single(self, index: int) -> dict:
        if index not in self._single:
            self._single[index] = self.reader[index]
        return self._single[index]

    def check(self, actual: list[dict], indices):
        assert_same(actual, [self.single(int(i)) for i in indices])


@pytest.fixture(
    scope="module",
    params=product(SAMPLES, (False, True)),
    ids=lambda p: f"{p[0]}-{'peaks' if p[1] else 'arrays'}",
)
def sample(request):
    sample = Sample(*request.param)
    yield sample
    sample.reader.close()


def test_list_in_requested_order(sample: Sample):
    order = np.random.default_rng(0).permutation(sample.size).tolist()
    sample.check(sample.reader.read_spectrum(order), order)
    sample.check(sample.reader[order[:4]], order[:4])
    sample.check(sample.reader[order[:1]], order[:1])


def test_kinds_of_list_input(sample: Sample):
    indices = [5, 2, 5, 0]
    ids = sample.reader.spectra["id"]
    inputs = [
        [5, ids.iloc[2], ids.iloc[5], 0],
        (i for i in indices),
        np.array(indices, dtype=np.int64),
        np.array(indices, dtype=np.uint64),
    ]
    for keys in inputs:
        sample.check(sample.reader[keys], indices)


@pytest.mark.parametrize("make_empty", [list, lambda: iter(()), lambda: np.array([], dtype=int)])
def test_empty_input(sample: Sample, make_empty):
    assert sample.reader[make_empty()] == []


def test_repeated_index_shares_no_memory(sample: Sample):
    keys = [0, 2, 0, 2, 0]
    spectra = sample.reader[keys]
    sample.check(spectra, keys)
    for (i, first), (j, second) in combinations(zip(keys, spectra), 2):
        if i == j:
            for name, values in first.items():
                if isinstance(values, np.ndarray):
                    assert not np.shares_memory(values, second[name]), name


def test_slice_over_many(sample: Sample):
    n = len(sample.reader)
    sample.check(sample.reader[0 : sample.size], range(sample.size))
    sample.check(sample.reader[n - 5 :], range(n - 5, n))


def test_slice_starts(sample: Sample):
    """Includes the starts around the last spectrum of each signal table."""
    n = len(sample.reader)
    starts = set(range(0, sample.size, sample.step))
    for store in (sample.reader.spectrum_data, sample.reader.spectrum_peak_data):
        if store is not None:
            starts.update(i for i in range(len(store) - 2, len(store) + 1) if 0 <= i < n)
    for start in sorted(starts):
        sample.check(sample.reader[start : start + 1], [start])


@pytest.mark.parametrize("keys", [[1, 2, 3], slice(1, 4)], ids=["list", "slice"])
def test_spectrum_without_signal(sample: Sample, keys, monkeypatch: pytest.MonkeyPatch):
    metadata = sample.reader.spectrum_metadata
    neighbours = sample.single(1), sample.single(3)

    def hide(name: str):
        original = getattr(metadata, name)
        monkeypatch.setattr(metadata, name, lambda i: np.nan if i == 2 else original(i))

    hide("data_point_count")
    hide("peak_count")
    alone = sample.reader[2]
    assert len(alone["m/z array"]) == len(alone["intensity array"]) == 0
    if isinstance(keys, slice):
        # The iterator behind slices does not name a kind when there is no signal
        alone["data_kind"] = None
    assert_same(sample.reader[keys], [neighbours[0], alone, neighbours[1]])


def record_row_groups(store: MzPeakArrayDataReader, monkeypatch: pytest.MonkeyPatch) -> list[int]:
    """Collect every row group that is requested from the Parquet handle."""
    requested = []

    def wrap(name: str):
        original = getattr(store.handle, name)
        signature = inspect.signature(original)

        def recording(*args, **kwargs):
            arguments = signature.bind(*args, **kwargs).arguments
            groups = arguments.get("row_groups", arguments.get("i"))
            if groups is None:
                groups = range(store.meta.num_row_groups)
            requested.extend([groups] if isinstance(groups, int) else groups)
            return original(*args, **kwargs)

        monkeypatch.setattr(store.handle, name, recording)

    for name in ("iter_batches", "read", "read_row_group", "read_row_groups"):
        wrap(name)
    return requested


def record_decodes(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Collect one entry for each decoded spectrum."""
    decoded = []

    def wrap(cls):
        original = cls.expand

        def recording(self, *args, **kwargs):
            decoded.append(cls.__name__)
            return original(self, *args, **kwargs)

        monkeypatch.setattr(cls, "expand", recording)

    wrap(_PointBatchCleaner)
    wrap(_ChunkBatchCleaner)
    return decoded


@pytest.fixture(
    scope="module",
    params=[("small", "point", 5000), ("small.chunked", "chunk", 10)],
    ids=["point", "chunk"],
)
def split(request, tmp_path_factory):
    """A signal table rewritten with small row groups, and the row groups of each spectrum in it."""
    name, column, size = request.param
    reader = MzPeakFile(Path(f"{name}.mzpeak"))
    original = reader.spectrum_data
    table = original.handle.read()
    metadata = {k: v for k, v in original.meta.metadata.items() if k != b"ARROW:schema"}
    path = tmp_path_factory.mktemp("split") / f"{column}.parquet"
    pq.write_table(table.replace_schema_metadata(metadata), path, row_group_size=size)

    store = MzPeakArrayDataReader(pq.ParquetFile(path), namespace="spectrum")
    store._delta_model_series = original._delta_model_series
    assert store.meta.num_row_groups == -(-table.num_rows // size)
    index = pc.struct_field(table[column], "spectrum_index").to_numpy()
    groups = {int(i): set((np.flatnonzero(index == i) // size).tolist()) for i in np.unique(index)}
    yield SimpleNamespace(reader=reader, original=original, store=store, groups=groups)
    store.close()
    reader.close()


def test_spectrum_spanning_row_groups(split):
    spanning = [i for i, groups in split.groups.items() if len(groups) >= 2][:3]
    assert any(len(split.groups[i]) >= 3 for i in spanning)
    neighbourhood = list(split.groups)[:6]
    expected = {i: split.original[i] for i in {*spanning, *neighbourhood}}
    for i in spanning:
        assert_same(split.store[i], expected[i])
        assert_same(split.store.read_data_by_row_group([i]), {i: expected[i]})
    assert_same(split.store.read_data_by_row_group(neighbourhood), {i: expected[i] for i in neighbourhood})


def test_no_repeated_or_unneeded_work(split, monkeypatch: pytest.MonkeyPatch):
    present = list(split.groups)
    targets = [present[7], present[1], present[2], present[4], present[1]]
    requested = record_row_groups(split.store, monkeypatch)
    decoded = record_decodes(monkeypatch)
    result = split.store.read_data_by_row_group(targets)
    assert result.keys() == set(targets)
    assert len(requested) == len(set(requested))
    assert set(requested) >= set().union(*(split.groups[i] for i in targets))
    assert len(decoded) == len(set(targets))


# Number of rows of each spectrum in the synthetic table. The other indices are absent.
ROWS = {0: 1, 1: 3, 4: 2, 5: 7, 9: 1, 10: 4}


def synthetic_store(row_group_size: int) -> tuple[MzPeakArrayDataReader, dict[int, dict]]:
    """A tiny point layout table and the arrays that each spectrum must have."""
    index = np.repeat(list(ROWS), list(ROWS.values())).astype(np.uint64)
    mz = 100.0 + np.arange(len(index))
    intensity = np.arange(len(index), dtype=np.float32)
    columns = {"mz": ("m/z array", "MS:1000523", "MS:1000514"), "intensity": ("intensity array", "MS:1000521", "MS:1000515")}
    entries = [
        {
            "path": f"point.{column}", "array_name": name, "buffer_format": "point",
            "context": "spectrum", "data_type": data_type, "array_type": array_type,
        }
        for column, (name, data_type, array_type) in columns.items()
    ]
    points = pa.StructArray.from_arrays(
        [pa.array(index), pa.array(mz), pa.array(intensity)], names=["spectrum_index", *columns]
    )
    table = pa.table({"point": points}).replace_schema_metadata(
        {"spectrum_array_index": json.dumps({"entries": entries})}
    )
    sink = pa.BufferOutputStream()
    pq.write_table(table, sink, row_group_size=row_group_size)
    store = MzPeakArrayDataReader(pq.ParquetFile(pa.BufferReader(sink.getvalue())), namespace="spectrum")
    expected = {i: {"m/z array": mz[index == i], "intensity array": intensity[index == i]} for i in ROWS}
    return store, expected


@pytest.mark.parametrize("row_group_size", [1, 2, 3, 4, 5, 7, 18])
def test_every_selection_of_a_small_table(row_group_size: int, monkeypatch: pytest.MonkeyPatch):
    """Covers every position of the row group borders relative to the requested spectra."""
    store, expected = synthetic_store(row_group_size)
    requested = record_row_groups(store, monkeypatch)
    for n in range(1, len(ROWS) + 1):
        for targets in combinations(ROWS, n):
            requested.clear()
            result = store.read_data_by_row_group(targets)
            assert_same(result, {i: expected[i] for i in targets}, f"{targets}")
            assert len(requested) == len(set(requested)), targets


# With four rows per group the groups hold the spectra 0-1, 4-5, 5, 5-10 and 10
@pytest.mark.parametrize("absent", [3, 99], ids=["between groups", "past the end"])
@pytest.mark.parametrize("others", [[], [1, 10]], ids=["alone", "with present"])
def test_absent_index(absent: int, others: list[int]):
    store, _ = synthetic_store(4)
    with pytest.raises(ValueError):
        store.read_data_by_row_group([*others, absent])


def test_absent_index_inside_a_group_is_left_out():
    """The statistics cannot rule it out, and `read_spectrum` fills in empty arrays."""
    store, expected = synthetic_store(4)
    assert_same(store.read_data_by_row_group([1, 7, 10]), {i: expected[i] for i in (1, 10)})


class FiniteStream:
    """Record batches of one struct column. Fails instead of letting a caller poll it forever."""

    def __init__(self, *batches: list[int]):
        self.batches = [
            pa.record_batch({"point": pa.StructArray.from_arrays([pa.array(b, pa.uint64())], names=["spectrum_index"])})
            for b in batches
        ]
        self.polls_after_end = 0

    def __iter__(self):
        return self

    def __next__(self) -> pa.RecordBatch:
        if self.batches:
            return self.batches.pop(0)
        self.polls_after_end += 1
        assert self.polls_after_end < 5, "the stream is polled after its end"
        raise StopIteration


@pytest.mark.parametrize(
    "target, remaining",
    [
        (2, {2: 2, 5: 2, 7: 1}),
        (3, {5: 2, 7: 1}),
        (4, {5: 2, 7: 1}),
        (5, {5: 2, 7: 1}),
        (6, {7: 1}),
        (9, {}),
    ],
)
def test_seek_stops_at_the_next_present_index(target: int, remaining: dict[int, int]):
    it = _BatchIterator(FiniteStream([0, 0, 2, 2], [5, 5, 7]))
    it.seek(target)
    assert {i: len(rows) for i, rows in it} == remaining
