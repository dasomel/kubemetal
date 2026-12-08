"""#38: Korean particles glued to identifiers must not hide them from lexical search."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "rag"))
from rag_host import lexical_query_tokens, lexical_search, split_script_boundaries  # noqa: E402

D26_TEXT = "D26은 배포 대상을 설정한다"
MLFLOW_TEXT = "MLflow의 포트는 5001번"
CHUNKS = [
    {"id": "a", "text": "관련 없는 문서 내용", "filename": "other.md", "source": "/d/other.md", "chunk_index": 0},
    {"id": "b", "text": D26_TEXT, "filename": "deploy-target.md", "source": "/d/deploy-target.md", "chunk_index": 0},
    {"id": "c", "text": MLFLOW_TEXT, "filename": "tracking.md", "source": "/d/tracking.md", "chunk_index": 0},
    {"id": "d", "text": "Apple Silicon Metal GPU memory tips", "filename": "en.md", "source": "/d/en.md", "chunk_index": 0},
]


def top_filename(query):
    results = lexical_search(CHUNKS, query, 3)
    return results[0]["filename"] if results else None


class ScriptBoundaryTests(unittest.TestCase):
    def test_identifier_with_attached_particle_in_document(self):
        for query in ("D26", "D26이란", "D26 의미는?"):
            with self.subTest(query=query):
                self.assertEqual(top_filename(query), "deploy-target.md")

    def test_mlflow_and_port_with_attached_particles(self):
        for query in ("MLflow", "5001", "mlflow 포트"):
            with self.subTest(query=query):
                self.assertEqual(top_filename(query), "tracking.md")

    def test_pure_korean_query_unchanged(self):
        self.assertEqual(top_filename("배포 대상을"), "deploy-target.md")
        self.assertEqual(top_filename("관련 없는"), "other.md")

    def test_pure_english_query_unchanged(self):
        self.assertEqual(top_filename("Metal memory"), "en.md")

    def test_returned_text_is_original(self):
        results = lexical_search(CHUNKS, "D26", 3)
        self.assertEqual(results[0]["text"], D26_TEXT)
        results = lexical_search(CHUNKS, "5001", 3)
        self.assertEqual(results[0]["text"], MLFLOW_TEXT)
        self.assertEqual(results[0]["filename"], "tracking.md")
        self.assertEqual(results[0]["source"], "/d/tracking.md")

    def test_operator_and_quote_injection_still_neutralized(self):
        for query in ('D26" OR "x', "text:D26은", "D26은 NEAR(배포)", '"', "*", "D26*"):
            with self.subTest(query=query):
                results = lexical_search(CHUNKS, query, 3)
                self.assertTrue(all(r["mode"] == "lexical" for r in results))

    def test_shared_splitter_boundaries(self):
        cases = {
            "D26은": "D26 은", "MLflow의": "MLflow 의", "5001번": "5001 번",
            "포트5001": "포트 5001", "D26이란?": "D26 이란?", "kube-router": "kube-router",
            "배포 대상": "배포 대상", "Qwen2-VL": "Qwen2-VL", "D26_은": "D26_은", "": "",
            # Halfwidth Hangul and Jamo Extended-B are Hangul too.
            "설정\uFFA1D26": "설정\uFFA1 D26", "D26\uD7B0": "D26 \uD7B0",
        }
        for raw, expected in cases.items():
            with self.subTest(raw=raw):
                self.assertEqual(split_script_boundaries(raw), expected)
        self.assertIsNone(split_script_boundaries(None))
        self.assertEqual(lexical_query_tokens("D26이란 의미는?"), ["D26", "이란", "의미는"])

    def test_null_text_chunk_is_tolerated(self):
        chunks = CHUNKS + [{"id": "n", "text": None, "filename": None, "source": None, "chunk_index": 0}]
        results = lexical_search(chunks, "D26이란", 5)
        self.assertEqual(results[0]["filename"], "deploy-target.md")


if __name__ == "__main__":
    unittest.main()
