from pathlib import Path

import numpy as np
import pyarrow as pa
import pytest
from mzpeak import MzPeakFile
from mzpeak.mz_reader import BufferFormat, MzPeakArrayDataReader
from pyarrow import parquet as pq

point_path = Path("small.mzpeak")
chunk_path = Path("small.chunked.mzpeak")
numpress_path = Path("small.numpress.mzpeak")
uv_path = Path("has_uv.mzpeak")


def assert_same_spectrum(one: dict, many: dict):
    assert one.keys() == many.keys()
    for key, value in one.items():
        if isinstance(value, np.ndarray):
            assert value.dtype == many[key].dtype, key
            np.testing.assert_array_equal(value, many[key], err_msg=key)
        else:
            assert repr(value) == repr(many[key]), key


def check_list_read(collection, keys: list, reference=None):
    """Compare reading ``keys`` as a list with reading them one by one."""
    reference = reference or collection
    for key, spec in zip(keys, collection.read_spectrum(keys), strict=True):
        assert_same_spectrum(reference.read_spectrum(key), spec)


def rewrite_signal(store: MzPeakArrayDataReader, table: pa.Table, path: Path, row_group_size: int):
    """Write ``table`` as a new signal file and return a reader like ``store`` for it."""
    pq.write_table(table, path, row_group_size=row_group_size)
    rewritten = MzPeakArrayDataReader(pq.ParquetFile(path))
    rewritten._delta_model_series = store._delta_model_series
    return rewritten


@pytest.mark.parametrize("path", [point_path, chunk_path, numpress_path, uv_path])
@pytest.mark.parametrize("prefer_peaks", [False, True])
def test_list_matches_single_reads(path: Path, prefer_peaks: bool):
    reader = MzPeakFile(path)
    reader.prefer_peaks = prefer_peaks
    keys = np.random.default_rng(0).permutation(len(reader)).tolist()
    check_list_read(reader, keys)


def test_wavelength_list_matches_single_reads():
    facet = MzPeakFile(uv_path).wavelength_data
    check_list_read(facet, list(range(0, len(facet), 10)))


def test_order_duplicates_ids_and_generators():
    reader = MzPeakFile(point_path)
    keys = [5, 0, 5, reader.spectra["id"].iloc[2]]
    result = reader.read_spectrum(keys)
    assert [s["index"] for s in result] == [5, 0, 5, 2]
    assert not np.shares_memory(result[0]["m/z array"], result[2]["m/z array"])
    assert [s["index"] for s in reader.read_spectrum(k for k in keys)] == [5, 0, 5, 2]
    from_array = reader[np.array([3, 1])]
    assert [s["index"] for s in from_array] == [3, 1]
    assert all(type(s["index"]) is int for s in from_array)
    assert reader.read_spectrum([]) == []
    assert reader.read_spectrum(k for k in []) == []
    with pytest.raises(KeyError):
        reader.read_spectrum([0, len(reader)])


@pytest.mark.parametrize("path, row_group_size", [(point_path, 5000), (chunk_path, 10)])
def test_spectra_crossing_row_groups(tmp_path: Path, path: Path, row_group_size: int):
    """Rewrite the signal files with small row groups so that spectra are split."""
    reference = MzPeakFile(path)
    reader = MzPeakFile(path)
    for name in ("spectrum_data", "spectrum_peak_data"):
        store = getattr(reader, name)
        rewritten = rewrite_signal(
            store, store.handle.read(), tmp_path / f"{name}.parquet", row_group_size
        )
        setattr(reader, name, rewritten)

    data_index = (
        reader.spectrum_data._point_index
        if reader.spectrum_data.buffer_format() == BufferFormat.Point
        else reader.spectrum_data._chunk_index
    )
    assert len(data_index.row_groups_for_index(0)) > 1

    for prefer_peaks in (False, True):
        reader.prefer_peaks = reference.prefer_peaks = prefer_peaks
        check_list_read(reader, list(range(12)), reference)


@pytest.mark.parametrize("path", [point_path, chunk_path])
def test_unsorted_row_group(tmp_path: Path, path: Path):
    """A list read does not rely on a row group being stored in index order."""
    reader = MzPeakFile(path)
    store = reader.spectrum_data
    table = store.handle.read()
    column = table.column_names[0]
    index = table[column].combine_chunks().field("spectrum_index").to_numpy()
    order = np.argsort(-index.astype(np.int64), kind="stable")
    reader.spectrum_data = rewrite_signal(
        store, table.take(order), tmp_path / "data.parquet", len(table)
    )
    # Single reads of the rewritten chunk file are not supported, compare with the original
    check_list_read(reader, list(range(8)), MzPeakFile(path))


def test_nested_lists_and_slices():
    reader = MzPeakFile(point_path)
    nested = reader[[[0, 1], 2, slice(3, 5)]]
    assert [s["index"] for s in nested[0]] == [0, 1]
    assert nested[1]["index"] == 2
    assert [s["index"] for s in nested[2]] == [3, 4]


def test_each_row_group_is_read_once(monkeypatch: pytest.MonkeyPatch):
    reader = MzPeakFile(point_path)
    handle = reader.spectrum_data.handle
    calls = []
    original = handle.read_row_group

    def counting(i, *args, **kwargs):
        calls.append(i)
        return original(i, *args, **kwargs)

    monkeypatch.setattr(handle, "read_row_group", counting)
    reader.read_spectrum([0, 1, 0])
    assert calls == [0]
