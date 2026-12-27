"""Metadata of many spectra must equal what the original per-spectrum algorithm returned."""

from pathlib import Path

import mzpeak.reader as reader_module
import numpy as np
import pandas as pd
import pyarrow as pa
import pytest
from mzpeak import MzPeakFile
from mzpeak.reader import (
    MzPeakChromatogramMetadataReader,
    MzPeakSpectrumMetadataReader,
    _AuxiliaryArrayDecoder,
    _format_param,
)

SAMPLES = [
    Path(f"{name}.mzpeak")
    for name in ("small", "small.chunked", "small.numpress", "small.unpacked", "has_uv", "diaPASEF.ref")
]

VALUE = pa.struct({"integer": pa.int64(), "float": pa.float64(), "string": pa.string()})
PARAM = pa.struct({"name": pa.string(), "accession": pa.string(), "value": VALUE, "unit": pa.string()})
PARAMS = pa.list_(PARAM)
AUXILIARY = pa.struct(
    {
        "data": pa.list_(pa.uint8()), "name": PARAM, "data_type": pa.string(),
        "compression": pa.string(), "unit": pa.string(), "parameters": PARAMS,
    }
)
ENTITY = {
    "index": pa.uint64(), "id": pa.string(), "ms level": pa.int64(),
    "parameters": PARAMS, "auxiliary_arrays": pa.list_(AUXILIARY),
}
SCAN = {"source_index": pa.uint64(), "start time": pa.float64(), "injection time": pa.float32(), "parameters": PARAMS}
PRECURSOR = {
    "source_index": pa.uint64(), "precursor_index": pa.uint64(), "precursor_id": pa.string(),
    "isolation_window": pa.struct({"target": pa.float64()}), "activation": pa.struct({"parameters": PARAMS}),
}
ION = {
    "source_index": pa.uint64(), "precursor_index": pa.uint64(), "mz": pa.float64(),
    "charge": pa.int64(), "parameters": PARAMS,
}

# The gap before 20 keeps the Arrow index. Entities from 3 on only make the tables longer than 8 rows.
ENTITIES = [*range(12), 20]
FILLER = [(i, 0) for i in ENTITIES[3:]]
KEYS = {"few rows": [2, 1], "many rows": ENTITIES[::-1]}


def param(name: str, **value) -> dict:
    return {"name": name, "accession": None, "value": value, "unit": None}


MIXED = [param("energy", float=35.0), param("note", string="x")]


def frame(rows: list[tuple], schema: dict, drop: tuple = ()) -> pd.DataFrame:
    table = pa.Table.from_pylist([dict(zip(schema, row)) for row in rows], pa.schema(schema))
    return table.to_pandas(types_mapper=pd.ArrowDtype).set_index(next(iter(schema))).drop(columns=list(drop))


def make_metadata(cls, precursors=(), ions=(), scans=None, params=MIXED, drop_precursor=(), drop_ion=()):
    """A metadata reader over small tables. ``precursors`` and ``ions`` are (entity, precursor_index) pairs."""
    meta = cls.__new__(cls)
    data = list(np.array([1.5, 2.5]).tobytes())
    auxiliary = [(data, param("wait time"), "MS:1000523", "MS:1000576", "UO:0000010", [])]
    auxiliary = [dict(zip(AUXILIARY.names, row)) for row in auxiliary]
    entities = frame([(i, f"id={i}", 2, MIXED, auxiliary if i == 2 else []) for i in ENTITIES], ENTITY)
    setattr(meta, "chromatograms" if cls is MzPeakChromatogramMetadataReader else "spectra", entities)
    meta.id_index = entities[["id"]].reset_index().set_index("id")["index"]
    if cls is MzPeakSpectrumMetadataReader:
        scans = ENTITIES if scans is None else scans
        meta.scans = frame([(i, n / 4, None if n % 2 else 0.1, MIXED) for n, i in enumerate(scans)], SCAN)
    meta.precursors = frame(
        [
            (i, p, None if n % 2 else f"id={n}", {"target": n / 2}, {"parameters": params})
            for n, (i, p) in enumerate([*precursors, *FILLER])
        ],
        PRECURSOR,
        drop_precursor,
    )
    meta.selected_ions = frame(
        [(i, p, 100.5 + n, None if n % 2 else 2, params) for n, (i, p) in enumerate([*ions, *FILLER])], ION, drop_ion
    )
    return meta


def reference(meta, i: int | str) -> dict:
    """The original algorithm: search every table for one spectrum or chromatogram."""
    if isinstance(i, str):
        i = meta.id_index[i]
    spec = meta._table().loc[i].to_dict()
    spec["parameters"] = [_format_param(v) for v in spec["parameters"]]
    if isinstance(meta, MzPeakSpectrumMetadataReader):
        scans = meta.scans.loc[i]
        if isinstance(scans, pd.DataFrame):
            spec["scans"] = scans.reset_index(drop=True).to_dict(orient="records")
        else:
            spec["scans"] = [scans.to_dict()]
        for scan in spec["scans"]:
            scan["parameters"] = [_format_param(v) for v in scan["parameters"]]
    try:
        spec["precursors"] = reference_precursors(meta, i)
    except KeyError:
        pass
    spec["index"] = i
    _AuxiliaryArrayDecoder._unpack(spec)
    return spec


def reference_precursors(meta, i: int) -> list[dict]:
    precursors = meta.precursors.loc[[i]].copy()
    precursors["activation"] = precursors["activation"].apply(
        lambda x: {k: v if k != "parameters" else [_format_param(vi) for vi in v] for k, v in x.items()}
    )
    try:
        ions = meta.selected_ions.loc[[i]].copy()
        ions["parameters"] = ions["parameters"].apply(lambda x: [_format_param(v) for v in x])
        if "precursor_index" in precursors.columns:
            per_precursor = {k: v.to_dict("records") for k, v in ions.groupby("precursor_index")}
            precursors["selected_ions"] = precursors["precursor_index"].map(per_precursor)
        else:
            precursors["selected_ions"] = [ions.to_dict("records")]
    except KeyError:
        pass
    return precursors.to_dict("records")


def assert_identical(actual, expected, where: str = "result"):
    """Compare values, types and key order recursively."""
    assert type(actual) is type(expected), f"{where}: {actual!r} != {expected!r}"
    if isinstance(expected, dict):
        assert list(actual) == list(expected), where
        for key in expected:
            assert_identical(actual[key], expected[key], f"{where}[{key!r}]")
    elif isinstance(expected, list):
        assert len(actual) == len(expected), where
        for n, (a, b) in enumerate(zip(actual, expected)):
            assert_identical(a, b, f"{where}[{n}]")
    elif isinstance(expected, np.ndarray):
        assert actual.dtype == expected.dtype, where
        np.testing.assert_array_equal(actual, expected, err_msg=where)
    elif expected is not pd.NA and not (isinstance(expected, float) and np.isnan(expected) and np.isnan(actual)):
        assert actual == expected, where


def read(meta, keys: list) -> list[dict]:
    if isinstance(meta, MzPeakSpectrumMetadataReader):
        return meta._read_list(keys)
    return [meta[key] for key in keys]


def check(meta, keys: list):
    assert_identical(read(meta, keys), [reference(meta, key) for key in keys])


@pytest.mark.parametrize("path", SAMPLES, ids=str)
def test_sample_files(path: Path):
    reader = MzPeakFile(path)
    metas = [reader.spectrum_metadata]
    if reader.wavelength_data is not None:
        metas.append(reader.wavelength_data.spectrum_metadata)
    for meta in metas:
        keys = np.random.default_rng(0).permutation(len(meta))[:60].tolist()
        check(meta, keys)
        check(meta, keys[:3])
        check(meta, keys[:1])
    chromatograms = reader.chromatogram_metadata
    check(chromatograms, chromatograms.chromatograms.index.tolist())


def test_public_list_read_with_ids_and_repeats():
    reader = MzPeakFile(SAMPLES[0])
    keys = [5, "0", 5, 2, "2"]
    keys = [reader.spectra["id"].iloc[int(key)] if isinstance(key, str) else key for key in keys]
    for key, spec in zip(keys, reader[keys], strict=True):
        expected = reference(reader.spectrum_metadata, key)
        assert_identical(dict(list(spec.items())[: len(expected)]), expected)
    assert reader[[]] == []


# (entity, precursor_index) of the rows in `precursors` and in `selected_ions`
CASES = {
    "no precursors": ([], []),
    "ions but no precursors": ([], [(2, 0)]),
    "no ions": ([(2, 0)], []),
    "several precursors": ([(2, 0), (2, 1)], [(2, 1), (2, 0), (2, 1)]),
    "precursor without ions": ([(2, 0), (2, 1)], [(2, 1)]),
    "ion without precursor": ([(2, 0)], [(2, 0), (2, 7)]),
    "only unmatched ions": ([(2, 0)], [(2, 7)]),
    "null index of an ion": ([(2, 0)], [(2, None), (2, 0)]),
    "null index of all ions": ([(2, 0)], [(2, None)]),
    "null index of a precursor": ([(2, None), (2, 0)], [(2, 0), (2, None)]),
    "repeated precursor index": ([(2, 0), (2, 0)], [(2, 0)]),
    "rows not adjacent": ([(2, 0), (1, 0), (2, 1)], [(1, 0), (2, 1), (1, 0), (2, 0)]),
}
both_readers = pytest.mark.parametrize("cls", [MzPeakSpectrumMetadataReader, MzPeakChromatogramMetadataReader])
both_paths = pytest.mark.parametrize("keys", KEYS.values(), ids=KEYS)


@both_readers
@both_paths
@pytest.mark.parametrize("precursors, ions", CASES.values(), ids=CASES)
def test_precursors_and_ions(cls, keys, precursors, ions):
    check(make_metadata(cls, precursors, ions), keys)


@both_readers
@both_paths
@pytest.mark.parametrize(
    "drop",
    [
        {"drop_precursor": ["precursor_index"]},
        {"drop_ion": ["precursor_index"]},
        {"drop_ion": ["parameters"]},
        {"drop_precursor": ["activation"]},
    ],
    ids=str,
)
def test_missing_columns(cls, keys, drop):
    check(make_metadata(cls, [(2, 0)], [(2, 0), (2, 1)], **drop), keys)


@both_readers
@both_paths
def test_integer_parameters(cls, keys):
    """Integers stay integers. The original returned 5.0 here, because pandas converted them to floats."""
    params = [param("count", integer=5), param("energy", float=35.0)]
    meta = make_metadata(cls, [(2, 0)], [(2, 0)], params=params)
    precursor = read(meta, keys)[keys.index(2)]["precursors"][0]
    for parameters in (precursor["activation"]["parameters"], precursor["selected_ions"][0]["parameters"]):
        assert_identical([p["value"] for p in parameters], [5, 35.0])


@both_paths
def test_explicit_ion_assignment(keys):
    """Literal values, independent of the reference implementation."""
    meta = make_metadata(MzPeakSpectrumMetadataReader, [(2, 0), (2, 1), (2, 2)], [(2, 1), (2, 0), (2, 1)])
    spec = meta._read_list(keys)[keys.index(2)]
    assert list(spec) == ["id", "ms level", "parameters", "scans", "precursors", "index", "wait time", "wait time unit"]
    first, second, third = spec["precursors"]
    assert [ion["mz"] for ion in first["selected_ions"]] == [101.5]
    assert [ion["mz"] for ion in second["selected_ions"]] == [100.5, 102.5]
    assert np.isnan(third["selected_ions"])
    assert pd.isna(first["selected_ions"][0]["charge"])
    assert [p["value"] for p in first["activation"]["parameters"]] == [35.0, "x"]


@both_paths
def test_several_scans_not_adjacent(keys):
    check(make_metadata(MzPeakSpectrumMetadataReader, scans=[2, *ENTITIES, 1, 2]), keys)


@pytest.mark.parametrize("key", [4, -1, 99, "unknown", True, 2], ids=repr)
def test_errors(key):
    """Unknown keys and a spectrum without scans (2) raise ``KeyError``, alone and in a list."""
    # Only entities 0 and 2 matter here; 4 is removed to leave a hole in the middle of the table
    meta = make_metadata(MzPeakSpectrumMetadataReader, scans=[i for i in ENTITIES if i != 2])
    meta.spectra = meta.spectra.drop(index=4)
    for attempt in (lambda: reference(meta, key), lambda: meta[key], lambda: meta._read_list([0, key])):
        with pytest.raises(KeyError):
            attempt()


@both_readers
@both_paths
def test_several_precursors_without_index_column(cls, keys):
    meta = make_metadata(cls, [(2, 0), (2, 1)], [(2, 0)], drop_precursor=["precursor_index"])
    for attempt in (lambda: reference(meta, 2), lambda: read(meta, keys)):
        with pytest.raises(ValueError):
            attempt()


def test_results_share_nothing():
    meta = make_metadata(MzPeakSpectrumMetadataReader, [(2, 0)], [(2, 0)])
    expected = reference(meta, 2)
    first, second = meta._read_list([2, 2])
    first["parameters"][0]["name"] = "changed"
    first["scans"][0]["parameters"].clear()
    first["precursors"][0]["activation"]["parameters"].clear()
    first["precursors"][0]["selected_ions"][0]["mz"] = 0.0
    first["wait time"][0] = -1
    assert_identical(second, expected)
    assert_identical(meta[2], expected)


def test_each_table_is_processed_once(monkeypatch: pytest.MonkeyPatch):
    meta = make_metadata(MzPeakSpectrumMetadataReader, [(2, 0)], [(2, 0)])
    names = {id(getattr(meta, name)): name for name in ("spectra", "scans", "precursors", "selected_ions")}
    calls = []
    original = reader_module._rows_by_index

    def counting(df, indices):
        calls.append(names[id(df)])
        return original(df, indices)

    monkeypatch.setattr(reader_module, "_rows_by_index", counting)
    meta._read_list([*ENTITIES, 2])
    assert sorted(calls) == sorted(names.values())
