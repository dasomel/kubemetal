"""#38: decomposed (NFD) Hangul and fullwidth forms must not hide matches from retrieval."""
import sys
import unicodedata
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "rag"))
from rag_host import classify_query, exact_search, lexical_form, lexical_search  # noqa: E402


def nfd(text):
    return unicodedata.normalize("NFD", text)


DEPLOY_NFD = nfd("배포 대상을 설정한다")
CHUNKS = [
    {"id": "a", "text": "관련 없는 문서 내용", "filename": "other.md", "source": "/d/other.md", "chunk_index": 0},
    {"id": "b", "text": DEPLOY_NFD, "filename": nfd("배포.md"), "source": "/d/" + nfd("배포.md"), "chunk_index": 0},
    {"id": "c", "text": "MLflow의 포트는 5001번", "filename": "tracking.md", "source": "/d/tracking.md", "chunk_index": 0},
    {"id": "d", "text": "ＭＬｆｌｏｗ ｔｒａｃｋｉｎｇ ｓｅｒｖｅｒ", "filename": "wide.md", "source": "/d/wide.md", "chunk_index": 0},
]


def filenames(query, k=4):
    return [r["filename"] for r in lexical_search(CHUNKS, query, k)]


class LexicalNormalizationTests(unittest.TestCase):
    def test_precondition_nfd_differs_from_nfc(self):
        self.assertNotEqual(DEPLOY_NFD, "배포 대상을 설정한다")

    def test_nfc_query_finds_nfd_document(self):
        found = filenames("배포 대상")
        self.assertTrue(found)
        self.assertEqual(found[0], nfd("배포.md"))

    def test_nfd_query_finds_nfc_document(self):
        found = filenames(nfd("관련 없는"))
        self.assertTrue(found)
        self.assertEqual(found[0], "other.md")

    def test_fullwidth_identifier_with_glued_particle_splits(self):
        # Needs NFKC: unfolded, "ＭＬｆｌｏｗ의" is one token and matches nothing.
        self.assertIn("tracking.md", filenames("ＭＬｆｌｏｗ의"))

    def test_fullwidth_both_directions(self):
        self.assertIn("tracking.md", filenames("ＭＬｆｌｏｗ"))
        self.assertIn("wide.md", filenames("MLflow"))
        self.assertEqual(filenames("server")[:1], ["wide.md"])

    def test_results_keep_original_text(self):
        results = lexical_search(CHUNKS, "배포", 1)
        self.assertEqual(len(results), 1)
        result = results[0]
        self.assertEqual(result["text"], DEPLOY_NFD)
        self.assertEqual(result["filename"], nfd("배포.md"))
        self.assertEqual(lexical_search(CHUNKS, "server", 1)[0]["text"], CHUNKS[3]["text"])

    def test_lexical_form(self):
        self.assertEqual(lexical_form(nfd("D26은")), "D26 은")
        self.assertEqual(lexical_form("Ｄ２６은"), "D26 은")
        self.assertIsNone(lexical_form(None))
        self.assertEqual(lexical_form(""), "")

    def test_operator_injection_still_neutralized(self):
        # Fullwidth quote/colon/star fold to ASCII under NFKC; they must still be plain terms.
        def ids(query):
            return [r["id"] for r in lexical_search(CHUNKS, query, 4)]
        cases = {"＂MLflow＂ OR ＂x＂": "MLflow OR x", "ｓｏｕｒｃｅ:MLflow": "source MLflow",
                 "MLflow＊": "MLflow"}
        for query, plain in cases.items():
            with self.subTest(query=query):
                self.assertTrue(ids(plain))
                self.assertEqual(ids(query), ids(plain))


class ExactNormalizationTests(unittest.TestCase):
    def test_nfc_filename_matches_nfd_stored_name(self):
        self.assertEqual([r["id"] for r in exact_search(CHUNKS, "배포.md", 3)], ["b"])
        self.assertEqual([r["id"] for r in exact_search(CHUNKS, "/d/배포.md", 3)], ["b"])

    def test_exact_returns_stored_form(self):
        self.assertEqual([r["filename"] for r in exact_search(CHUNKS, "배포.md", 3)], [nfd("배포.md")])

    def test_exact_does_not_fold_compatibility_forms(self):
        self.assertEqual(exact_search(CHUNKS, "ｔｒａｃｋｉｎｇ.md", 3), [])

    def test_none_metadata_tolerated(self):
        chunks = CHUNKS + [{"id": "n", "text": None, "filename": None, "source": None, "chunk_index": 0}]
        self.assertEqual([r["id"] for r in exact_search(chunks, "배포.md", 3)], ["b"])


class ClassifierNormalizationTests(unittest.TestCase):
    def test_nfd_korean_question_routes_like_nfc(self):
        for query in ("D26이 뭐야?", "왜 D26", "D26 알려줘"):
            with self.subTest(query=query):
                self.assertEqual(classify_query(nfd(query)), classify_query(query))

    def test_fullwidth_routes_like_ascii(self):
        for query in ("Ｄ２６", "ｖ１．２．３", "ｗｈａｔ ｉｓ Ｄ２６"):
            with self.subTest(query=query):
                self.assertEqual(classify_query(query), classify_query(unicodedata.normalize("NFKC", query)))

    def test_whitespace_only_is_empty(self):
        self.assertEqual(classify_query("　 "), ("lexical", "empty_query"))
        self.assertEqual(classify_query(""), ("lexical", "empty_query"))


if __name__ == "__main__":
    unittest.main()
