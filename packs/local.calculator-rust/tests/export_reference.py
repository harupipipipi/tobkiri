"""Capture the original Calculator's numeric display and validation results."""

from pathlib import Path
import json
import random
import runpy
import warnings


def cases() -> list[str]:
    """Cover syntax, runtime bounds, rounding and signed results."""
    expressions = [
        "",
        " ",
        "\x1c2 + 3\x1f",
        " 6 * 7 ",
        "-(3 + 4)",
        "-2**2",
        "2**-2**2",
        "2**2**2",
        "+4 / 2",
        "10 // 3",
        "10 % 3",
        "1.5 + 0.25",
        ".5+1.",
        "1e-5",
        "1e-4",
        "1e15",
        "1e16",
        "0b_0011 + 0x_aa + 0o_77 + 100_003",
        "00 + 0_0",
        "0123",
        "1__2",
        "1_",
        "(2\n+ 3)",
        "2 + \\\n3",
        "(2 # comment\n+ 3)",
        "2 + 3 # comment",
        "1\n2",
        "0 / -2",
        "0.0 // -2",
        "0 % -2.0",
        "-4.0 % 2",
        "-0.0 ** 1",
        "(-0.0) ** 3",
        "(-0.0) ** -1",
        "1e308 * 10",
        "1e308 / 1e-308",
        "1e308 // 1e-308",
        "(1.0e308) ** 2.0",
        "1e309",
        "5e-324",
        "1e-324",
        "(2**100)**40",
        "(2**100)**41",
        "0**0",
        "(2**100)**40 * 0",
        "(2**100)**40 * 2**100",
        "(2**100)**40 / (2**80)**50",
        "0.5 + (2**100)**40",
        "2**101",
        "2**-101",
        "2**(-100.000001)",
        "2**(101/1)",
        "1/(2**100)**10",
        "1/((2**100)**10 * 2**74)",
        "1/((2**100)**10 * 2**75)",
        "3/((2**100)**10 * 2**75)",
        "-1/((2**100)**10 * 2**75)",
        "(2**53 + 1) / 2**53",
        "(2**53 + 3) / 2**53",
        "9007199254740993 + 0.0",
        "(2**100)**10 * 2**23 / 1",
        "(2**100)**10 * 2**24 / 1",
        *(f"{left}{op}{right}" for left in [-7, -7.0, 7, 7.0]
          for right in [-3, -3.0, 3, 3.0] for op in ["//", "%", "/"]),
        "1 / 0",
        "1 % 0.0",
        "1.0 // -0.0",
        "(-1) ** .5",
        "9.05896237719814 ** 5.209825236975949",
        "9.960423138139726 ** 1.1250608414388843",
        "2.5983452125703703 ** -98.30394750726623",
        "1.122590693190138 ** 70.7974261571355",
        "1.6046340430442905 ** 97.90245339163332",
        "3.015698057467629 ** 26.740874783371908",
        "3.834549071879597 ** 24.125700988337258",
        " + ".join(["(2.0 ** 3.0)"] * 16),
        "True",
        "None",
        "...",
        "'text'",
        "b'text'",
        "1j",
        "[1]",
        "(1, 2)",
        "calculate('3 + 5')",
        "(1).real",
        "q",
        "1 << 4",
        "f'{1+2}'",
        "lambda *args, **kwargs: 1",
        "[i for i in a if b]",
        "４+２",
        "0x8" + "0" * 1023,
        "0x1" + "0" * 1024,
        "1+" * 42 + "1",
        "1+" * 43 + "1",
        "-" * 32 + "2",
        "-" * 33 + "2",
        "-" * 64 + "2",
        "(" * 200 + "2" + ")" * 200,
        "(" * 201 + "2" + ")" * 201,
        "2 # " + "x" * 2044,
        "2 # " + "x" * 2045,
        "[" + ",".join(["x"] * 62) + "]",
        "[" + ",".join(["x"] * 63) + "]",
        "f(" + ",".join(f"a{i}=1" for i in range(65)) + ")",
    ]
    integers = random.Random(1520)
    for _ in range(120):
        numerator = integers.getrandbits(integers.randrange(1, 1100))
        denominator = 1 + integers.getrandbits(integers.randrange(1, 1100))
        expressions.append(f"({numerator}) / (-{denominator})")
    reals = random.Random(20)
    for _ in range(40):
        expressions.append(f"{reals.uniform(0.1, 10)!r} ** {reals.uniform(-7, 7)!r}")
    return expressions


def main() -> None:
    """Use the original production function as the arithmetic oracle."""
    root = Path(__file__).resolve().parents[3]
    calculator = root / (
        "tobkiri_runtime/ecosystem/rumi_default_tools_pack/domain/tool/calculator.py"
    )
    calculate = runpy.run_path(str(calculator))["calculate"]
    reference = []
    warnings.simplefilter("ignore", SyntaxWarning)
    for expression in cases():
        try:
            value = calculate(expression)
            reference.append({"expression": expression, "value": str(value)})
        except ValueError as error:
            reference.append({"expression": expression, "error": str(error)})
    print(json.dumps(reference, ensure_ascii=True, allow_nan=False))


if __name__ == "__main__":
    main()
