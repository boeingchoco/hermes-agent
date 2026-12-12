"""Ordinary shell text needs one lexical step per character even on the fast path."""

import pytest

from approval.detection import parser_budget as parser


def test_plain_text_spends_each_step_without_repeated_prefix_probes():
    class Text(str):
        probes = 0

        def startswith(self, *args, **kwargs):
            self.probes += 1
            return super().startswith(*args, **kwargs)

    text = Text("printf hello world " * 128)
    with parser.parser_budget(text):
        budget = parser.active()
        assert budget is not None
        before = budget.remaining
        steps = list(parser._scan_shell(text, subst="uq", brace=True, comments=True))
        assert steps == [("char", i, i + 1, None) for i in range(len(text))]
        assert before - budget.remaining == len(text)
    assert text.probes == 0


def test_ordinary_characters_still_stop_at_the_exact_budget_boundary():
    with parser.parser_budget("abc"):
        budget = parser.active()
        assert budget is not None
        budget.remaining = 2
        steps = parser._scan_shell("abc", comments=True)
        assert next(steps) == ("char", 0, 1, None)
        assert next(steps) == ("char", 1, 2, None)
        with pytest.raises(parser.ParserBudgetExceeded):
            next(steps)
