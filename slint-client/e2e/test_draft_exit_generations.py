"""Run the driver's pure Swift ownership check without AppKit or a profile."""

import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest


class DraftExitGenerationsTest(unittest.TestCase):
    @unittest.skipUnless(shutil.which("swift"), "Swift is required for the pure generation check")
    def test_independent_generations_and_replacements(self):
        source = Path(__file__).with_name("macos.swift").read_text(encoding="utf-8")
        declarations = []
        for name in ("DraftExitBinding", "DraftExitSelection", "DraftExitGenerations"):
            declaration = re.search(
                rf"^    private struct {name}\b.*?^    }}", source, re.MULTILINE | re.DOTALL,
            )
            self.assertIsNotNone(declaration, name)
            declarations.append(textwrap.dedent(declaration[0]))
        checks = r"""
let account = String(repeating: "1", count: 64)
let binding = DraftExitBinding(account: account, generation: String(repeating: "a", count: 64))
let first = DraftExitSelection(binding: binding, revision: 1)
let reselected = DraftExitSelection(binding: binding, revision: 3)
let replacement = DraftExitSelection(
    binding: DraftExitBinding(account: account, generation: String(repeating: "b", count: 64)), revision: 1)
let neighbor = DraftExitSelection(
    binding: DraftExitBinding(account: String(repeating: "2", count: 64), generation: binding.generation), revision: 1)
let draft = Data(".generation-0123456789ABCDEFGHIJKLMN".utf8)
let newDraft = Data(".generation-ABCDEFGHIJKLMNOPQRSTUVWX".utf8)
precondition(draft != Data(binding.generation.utf8))
guard let saved = DraftExitGenerations(session: first, draft: draft) else {
    fatalError("The exact profile has two valid independent generations")
}
precondition(saved.matches(session: first, draft: draft))
precondition(!saved.matches(session: reselected, draft: draft))
precondition(!saved.matches(session: replacement, draft: draft))
precondition(!saved.matches(session: first, draft: newDraft))
precondition(!saved.matches(session: neighbor, draft: draft))
precondition(!saved.matches(session: first, draft: nil))
precondition(DraftExitGenerations(session: first, draft: Data()) == nil)
precondition(DraftExitGenerations(session: first, draft: Data([255])) == nil)
precondition(DraftExitGenerations(session: first, draft: Data("invalid\n".utf8)) == nil)
"""
        with tempfile.TemporaryDirectory() as scratch:
            script = Path(scratch) / "generations.swift"
            test = "func checkGenerations() {\n" + textwrap.indent(checks.strip(), "    ")
            test += "\n}\ncheckGenerations()\n"
            script.write_text("\n\n".join(("import Foundation", *declarations, test)), encoding="utf-8")
            result = subprocess.run(
                ["swift", "-module-cache-path", str(Path(scratch) / "modules"), str(script)],
                cwd=scratch, env={**os.environ, "CLANG_MODULE_CACHE_PATH": str(Path(scratch) / "clang")},
                capture_output=True, timeout=60, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
