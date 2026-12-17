import unittest
from calc import apply_discount


class CalcTests(unittest.TestCase):
    def test_twenty_percent_discount(self):
        self.assertEqual(apply_discount(100.0, 20.0), 80.0)

    def test_zero_discount(self):
        self.assertEqual(apply_discount(50.0, 0.0), 50.0)

    def test_invalid_percent_raises(self):
        with self.assertRaises(ValueError):
            apply_discount(10.0, 120.0)


if __name__ == "__main__":
    unittest.main()
