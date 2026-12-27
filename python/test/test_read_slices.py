"""Reading a slice of spectra must equal reading each of them alone."""

from itertools import product
from pathlib import Path

import numpy as np
import pandas as pd
import pyarrow as pa
import pytest
from mzpeak import MzPeakFile
from mzpeak.mz_reader import _BatchIterator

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


def test_spectrum_without_signal(sample: Sample, monkeypatch: pytest.MonkeyPatch):
    metadata = sample.reader.spectrum_metadata
    neighbours = sample.single(1), sample.single(3)

    def hide(name: str):
        original = getattr(metadata, name)
        monkeypatch.setattr(metadata, name, lambda i: np.nan if i == 2 else original(i))

    hide("data_point_count")
    hide("peak_count")
    alone = sample.reader[2]
    assert len(alone["m/z array"]) == len(alone["intensity array"]) == 0
    # The iterator behind slices does not name a kind when there is no signal
    alone["data_kind"] = None
    assert_same(sample.reader[1:4], [neighbours[0], alone, neighbours[1]])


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
