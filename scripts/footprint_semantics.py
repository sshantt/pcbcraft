"""Record-local checks shared by both offline footprint validation commands."""


def validate_net_tie(definition: dict) -> None:
    """After schema validation, reject tie members absent from the same footprint."""
    if "net_tie" not in definition:
        return
    numbers = {pad["number"] for pad in definition["pads"]}
    for number in definition["net_tie"]["pads"]:
        if number not in numbers:
            raise ValueError(f"net-tie pad {number} is not a pad of this footprint")
