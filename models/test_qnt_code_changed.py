"""Unit tests for models/qnt_code_changed.py."""

import unittest

from qnt_code_changed import strip_quint_comments


class StripQuintCommentsTest(unittest.TestCase):
    """Tests for comment-stripping Quint diff detection."""

    def test_ignores_line_and_block_comments_and_blank_lines(self) -> None:
        old = "// old note\nmodule m {\n  /* block */\n  val x = 1\n}\n"
        new = "// updated note\n\nmodule m {\n  val x = 1 // inline\n}\n"
        self.assertEqual(strip_quint_comments(old), strip_quint_comments(new))

    def test_preserves_slashes_inside_string_literals(self) -> None:
        a = 'module m { val u = "https://example.com" }'
        b = 'module m { val u = "https://other.com" }'
        self.assertNotEqual(strip_quint_comments(a), strip_quint_comments(b))

    def test_detects_real_logic_change(self) -> None:
        a = "module m { val x = 1 }"
        b = "module m { val x = 2 }"
        self.assertNotEqual(strip_quint_comments(a), strip_quint_comments(b))


if __name__ == "__main__":
    unittest.main()
