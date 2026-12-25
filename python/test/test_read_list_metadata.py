# These tests are disabled. `test_spectrum_metadata_list.py` covers the same change and replaces them.
#
# Problem they did not detect: an integer was read as a float.
# If an integer parameter of an activation or a selected ion (count = 5) was stored next to a parameter
# without an integer value (energy = 35.0), the original per-spectrum code returned 5.0 instead of 5,
# because pandas converted the integers to floats. The list read returns 5, the value stored in the file.
# See `test_integer_parameters` in `test_spectrum_metadata_list.py`.

# from pathlib import Path
#
# import numpy as np
# import pandas as pd
# import pyarrow as pa
# import pytest
# from mzpeak import MzPeakFile
#
# point_path = Path("small.mzpeak")
# chunk_path = Path("small.chunked.mzpeak")
# numpress_path = Path("small.numpress.mzpeak")
# uv_path = Path("has_uv.mzpeak")
#
#
# def assert_same(one, many, path: str = ""):
#     """Compare two values recursively, including types, key order and missing values."""
#     assert type(one) is type(many), path
#     if isinstance(one, dict):
#         assert list(one) == list(many), path
#         for key in one:
#             assert_same(one[key], many[key], f"{path}/{key}")
#     elif isinstance(one, list):
#         assert len(one) == len(many), path
#         for i, (a, b) in enumerate(zip(one, many)):
#             assert_same(a, b, f"{path}/{i}")
#     elif isinstance(one, np.ndarray):
#         assert one.dtype == many.dtype, path
#         np.testing.assert_array_equal(one, many, err_msg=path)
#     else:
#         assert repr(one) == repr(many), path
#
#
# def mutable_ids(value) -> set[int]:
#     """The identities of all containers and arrays inside ``value``."""
#     if isinstance(value, dict):
#         return {id(value)}.union(*map(mutable_ids, value.values()))
#     if isinstance(value, list):
#         return {id(value)}.union(*map(mutable_ids, value))
#     return {id(value)} if isinstance(value, np.ndarray) else set()
#
#
# def check_list_read(metadata, keys: list) -> list[dict]:
#     """Compare reading ``keys`` as a list with reading them one by one."""
#     many = metadata._read_list(keys)
#     assert len(many) == len(keys)
#     for key, spec in zip(keys, many):
#         assert_same(metadata[key], spec, str(key))
#     return many
#
#
# def with_index(df: pd.DataFrame, index: list[int], **columns) -> pd.DataFrame:
#     """Reindex the rows of ``df``, using the index type of tables that are not contiguous."""
#     df = df.copy()
#     df.index = pd.Index(index, dtype=pd.ArrowDtype(pa.uint64()), name="source_index")
#     for name, values in columns.items():
#         df[name] = pd.array(values, dtype=pd.ArrowDtype(pa.uint64()))
#     return df
#
#
# @pytest.fixture
# def metadata():
#     """Spectra 0 to 47, where the tests replace the tables they need."""
#     return MzPeakFile(point_path).spectrum_metadata
#
#
# @pytest.mark.parametrize("path", [point_path, chunk_path, numpress_path, uv_path])
# @pytest.mark.parametrize("flatten_columns", [False, True])
# def test_list_matches_single_reads(path: Path, flatten_columns: bool):
#     metadata = MzPeakFile(path, flatten_columns=flatten_columns).spectrum_metadata
#     check_list_read(metadata, np.random.default_rng(0).permutation(len(metadata)).tolist())
#
#
# def test_wavelength_list_matches_single_reads():
#     metadata = MzPeakFile(uv_path).wavelength_data.spectrum_metadata
#     check_list_read(metadata, list(range(len(metadata))))
#
#
# def test_keys(metadata):
#     ids = metadata.spectra["id"]
#     specs = check_list_read(metadata, [5, ids.iloc[2], 0, ids.iloc[5]])
#     assert [s["index"] for s in specs] == [5, 2, 0, 5]
#     assert [s["id"] for s in specs] == [ids.iloc[i] for i in (5, 2, 0, 5)]
#     assert metadata._read_list([]) == []
#
#
# @pytest.mark.parametrize("key", [48, -1, "no such id", True, None])
# def test_unknown_key(metadata, key):
#     with pytest.raises(KeyError):
#         metadata[key]
#     with pytest.raises(KeyError):
#         metadata._read_list([0, 1, key])
#
#
# def test_duplicates_share_nothing(metadata):
#     first, _, second = check_list_read(metadata, [2, 0, 2])
#     assert first["precursors"][0]["selected_ions"]
#     assert not mutable_ids(first) & mutable_ids(second)
#
#
# def test_non_contiguous_index(metadata):
#     kept = [40, 3, 17, 4] + list(range(20, 30))
#     metadata.spectra = with_index(metadata.spectra.iloc[kept], kept)
#     metadata.scans = with_index(metadata.scans.iloc[kept], kept)
#     for spec, i in zip(check_list_read(metadata, sorted(kept)), sorted(kept)):
#         assert spec["id"].endswith(f"scan={i + 1}")
#     with pytest.raises(KeyError):
#         metadata._read_list([3, 5])
#
#
# def test_several_scans(metadata):
#     rows = [0, 1, 2, 3, 4]
#     metadata.scans = with_index(metadata.scans.iloc[rows], [7, 3, 7, 5, 7], scan_index=rows)
#     for keys in ([3, 5, 7], [7]):
#         specs = check_list_read(metadata, keys)
#         found = {s["index"]: [scan["scan_index"] for scan in s["scans"]] for s in specs}
#         assert found == {k: {3: [1], 5: [3], 7: [0, 2, 4]}[k] for k in keys}
#     with pytest.raises(KeyError):
#         metadata._read_list([3, 4])
#
#
# def set_precursors(metadata, precursors: list[tuple], ions: list[tuple]):
#     """Replace both tables with rows given as (spectrum index, ``precursor_index``)."""
#     for name, rows in (("precursors", precursors), ("selected_ions", ions)):
#         index, precursor_index = zip(*rows)
#         table = getattr(metadata, name).iloc[: len(rows)]
#         table = with_index(table, list(index), precursor_index=list(precursor_index))
#         setattr(metadata, name, table)
#     # Tells the ions apart
#     metadata.selected_ions["selected_ion_index"] = pd.array(
#         range(len(ions)), dtype=pd.ArrowDtype(pa.uint64())
#     )
#
#
# def ion_layout(spec: dict):
#     """The ``selected_ion_index`` of the ions of each precursor, None where there are none."""
#     return [
#         [ion["selected_ion_index"] for ion in p["selected_ions"]]
#         if isinstance(p["selected_ions"], list)
#         else None
#         for p in spec["precursors"]
#     ]
#
#
# def test_several_precursors_and_ions(metadata):
#     set_precursors(
#         metadata,
#         # Spectrum 9 has an unnumbered precursor, spectrum 2 has no ions
#         [(5, 0), (9, 0), (5, 1), (2, 0), (9, None), (5, 2)],
#         # The last ion of spectrum 5 belongs to no precursor, spectrum 1 only has ions
#         [(5, 1), (9, 0), (5, 0), (5, 1), (9, None), (1, 0), (5, 8)],
#     )
#     for keys in ([0, 1, 2, 5, 9], [9, 5, 2, 1, 0]):
#         specs = {s["index"]: s for s in check_list_read(metadata, keys)}
#         assert "precursors" not in specs[0]
#         assert "precursors" not in specs[1]
#         assert len(specs[2]["precursors"]) == 1
#         assert "selected_ions" not in specs[2]["precursors"][0]
#         assert ion_layout(specs[5]) == [[2], [0, 3], None]
#         assert ion_layout(specs[9]) == [[1], None]
#         missing = specs[5]["precursors"][2]["selected_ions"]
#         assert isinstance(missing, float) and np.isnan(missing)
#
#
# def test_missing_precursor_index(metadata):
#     set_precursors(metadata, [(5, 0), (9, 0)], [(5, 0), (5, 0), (9, 0)])
#     ions = metadata.selected_ions
#     # Without the column in either table, or only in the precursors
#     metadata.selected_ions = ions.drop(columns="precursor_index")
#     for spec in check_list_read(metadata, [5, 9]):
#         assert "selected_ions" not in spec["precursors"][0]
#     metadata.precursors = metadata.precursors.drop(columns="precursor_index")
#     assert [ion_layout(s) for s in check_list_read(metadata, [9, 5])] == [[[2]], [[0, 1]]]
#
#     # The ions of several precursors can not be told apart
#     metadata.precursors = with_index(metadata.precursors, [5, 5])
#     with pytest.raises(ValueError):
#         metadata[5]
#     with pytest.raises(ValueError):
#         metadata._read_list([9, 5])
#
#
# def test_missing_activation(metadata):
#     metadata.precursors = metadata.precursors.drop(columns="activation")
#     assert not any("precursors" in s for s in check_list_read(metadata, list(range(10))))
#
#
# def test_auxiliary_arrays(metadata):
#     values = np.array([1.5, 2.5, 3.5])
#     arrow_type = metadata.spectra["auxiliary_arrays"].dtype.pyarrow_dtype
#     param = {f.name: None for f in arrow_type.value_type.field("name").type}
#     value = {f.name: None for f in arrow_type.value_type.field("name").type.field("value").type}
#     array = {f.name: None for f in arrow_type.value_type} | {
#         "data": values.tobytes(),
#         "compression": "MS:1000576",
#         "data_type": "MS:1000523",
#         "name": param | {"name": "wavelength array", "accession": "MS:1000617", "value": value},
#         "unit": "UO:0000018",
#         "parameters": [],
#     }
#     column = pa.array([[array], None] + [[]] * (len(metadata) - 2), type=arrow_type)
#     metadata.spectra["auxiliary_arrays"] = pd.arrays.ArrowExtensionArray(column)
#
#     specs = check_list_read(metadata, [0, 1, 2, 0])
#     for spec in (specs[0], specs[3]):
#         np.testing.assert_array_equal(spec["wavelength array"], values)
#         assert spec["wavelength array unit"] == "UO:0000018"
#     assert not np.shares_memory(specs[0]["wavelength array"], specs[3]["wavelength array"])
#     assert "auxiliary_arrays" not in specs[0]
#     assert "wavelength array" not in specs[2]
#
#
# def test_chromatogram_precursors(metadata):
#     """Chromatograms share the precursor handling with spectra."""
#     chromatograms = MzPeakFile(point_path).chromatogram_metadata
#     assert "precursors" not in chromatograms[0]
#     set_precursors(metadata, [(0, 0), (0, 1)], [(0, 1), (0, 0), (0, 1)])
#     chromatograms.precursors = metadata.precursors
#     chromatograms.selected_ions = metadata.selected_ions
#     assert ion_layout(chromatograms[0]) == [[1], [0, 2]]
#     assert_same(metadata[0]["precursors"], chromatograms[0]["precursors"])
