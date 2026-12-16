import unittest

from gallery_dl.extractor.ganknow import GanknowExtractor


class TestGanknowExtractor(unittest.TestCase):

    def extract_url(self, url):
        extractor = object.__new__(GanknowExtractor)
        extractor.previews = False
        post = {
            "id": "post",
            "postMedia": [{
                "id": "media",
                "sort": 0,
                "type": "image",
                "url": url,
            }],
        }
        return extractor._extract_files(post)[0]["url"]

    def test_googleusercontent_subdomain(self):
        url = "https://lh3.googleusercontent.com/image?size=100#preview"
        self.assertEqual(
            self.extract_url(url),
            "https://lh3.googleusercontent.com/image=s0?size=100#preview",
        )

    def test_googleusercontent_text_outside_authority(self):
        urls = (
            "https://attacker.example/.googleusercontent.com/image",
            "https://googleusercontent.com.attacker.example/image",
            "https://lh3.googleusercontent.com@attacker.example/image",
        )
        for url in urls:
            with self.subTest(url=url):
                self.assertEqual(self.extract_url(url), url)

    def test_malformed_authority_is_left_unchanged(self):
        urls = (
            "https://[lh3.googleusercontent.com/image",
            "https://lh3.googleusercontent.com:invalid/image",
        )
        for url in urls:
            with self.subTest(url=url):
                self.assertEqual(self.extract_url(url), url)


if __name__ == "__main__":
    unittest.main()
