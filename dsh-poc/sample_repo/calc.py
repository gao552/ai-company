def apply_discount(price: float, percent: float) -> float:
    """Apply a percentage discount (0-100) to price and round to 2 decimals."""
    if price < 0 or not (0 <= percent <= 100):
        raise ValueError("invalid price or discount percent")
    # Intentional bug for PoC: adds instead of subtracts!
    return round(price * (1 + percent / 100.0), 2)
