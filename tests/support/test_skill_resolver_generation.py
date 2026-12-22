"""Keep shipped skill guidance tied to the running resolver generation."""
import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]


class ResolverGenerationGuidance(unittest.TestCase):
    def test_shipped_skills_have_no_fixed_generation(self):
        for path in sorted((ROOT / "skills").glob("*.md")):
            with self.subTest(path=path.name):
                text = path.read_text()
                prose = re.sub(r"(?ms)^\s*```.*?^\s*```.*?$", "", text)
                self.assertNotRegex(prose.lower(), r"generation[^.\n]{0,40}\b[0-9]{1,3}\b")
                self.assertNotRegex(prose.lower(), r"not exactly\s+[0-9]+")
                self.assertIn("running binary", prose)


if __name__ == "__main__":
    unittest.main()
