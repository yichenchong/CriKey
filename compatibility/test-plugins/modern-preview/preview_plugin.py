"""Selected-only previews, including bounded failures that preserve their worker."""

import asyncio
import os
from crikey_sdk import Item, Plugin, Preview, PreviewImage, PreviewValue


def rows():
    return [Item(stable_id=key, label=label, target=key, preview_deferred=True,
                 metadata={"fixture.pid": str(os.getpid())})
            for key, label in (("A", "A — delayed preview"),
                               ("B", "B — immediate preview"),
                               ("error", "Preview error"),
                               ("empty", "Empty preview"),
                               ("aggregate", "Oversized escaped metadata"),
                               ("escaped-log", "Oversized escaped preview frame"),
                               ("image", "Bounded RGBA preview"))]


class PreviewPlugin(Plugin):
    def build_catalog(self):
        self._selected_details = {item.stable_id: "Selected " + item.stable_id for item in rows()}
        return rows()

    def suggest(self, query, context):
        # This cache exists only on the exact instance that produced these rows.
        # A second preview process must fail rather than invent matching state.
        self._selected_details = {item.stable_id: "Selected " + item.stable_id for item in rows()}
        for item in rows():
            context.emit(item)

    async def preview(self, item, context):
        detail = self._selected_details[item.stable_id]
        if item.stable_id == "A":
            # Deliberately finish late: cancellation/presentation admission must
            # still prevent A from overwriting a newly selected B.
            await asyncio.sleep(0.25)
        if item.stable_id == "error":
            raise RuntimeError("fixture preview failure")
        if item.stable_id == "empty":
            return None
        if item.stable_id == "aggregate":
            # Every string fits 8 KiB, but together they exceed the 256 KiB
            # content budget and would expand past 12 MiB on the JSON wire.
            return Preview(values=tuple(PreviewValue("\0" * 8192, "\0" * 8192)
                                        for _ in range(128)))
        if item.stable_id == "escaped-log":
            # Content is valid; captured NULs still expand past the frame cap.
            for _ in range(512):
                context.log("\0" * 4096)
            return Preview(text=detail)
        if item.stable_id == "image":
            return Preview(image=PreviewImage(1, 1, bytes((32, 160, 220, 255))))
        return Preview(text=detail,
                       values=(PreviewValue("Item", item.stable_id),
                               PreviewValue("Documentation", "https://example.org/", "link")))


class CatalogOnly(PreviewPlugin):
    """Only catalog construction initializes the selected item's state."""

    def suggest(self, query, context):
        return None


class WithoutPreview(Plugin):
    """Suggestions stay usable even when deferred preview is unavailable."""

    def suggest(self, query, context):
        context.emit(rows()[1])


class CatalogRaises(WithoutPreview):
    """A catalog exception must not disable this lazy suggestion provider."""

    def build_catalog(self):
        raise RuntimeError("fixture catalog failure")


class IdleExit(CatalogOnly):
    """Exit on a filesystem signal, without another host transport call."""

    def build_catalog(self):
        import pathlib
        import threading
        import time

        marker = pathlib.Path(__file__).with_name("exit-now")

        def exit_when_signalled():
            while not marker.exists():
                time.sleep(0.001)
            os._exit(21)

        threading.Thread(target=exit_when_signalled, daemon=True).start()
        return super().build_catalog()


class IdleExitSuggestions(IdleExit):
    """Idle controlled death with executable rows for settlement tests."""

    def suggest(self, query, context):
        from crikey_sdk import Action

        self._selected_details = {item.stable_id: "Selected " + item.stable_id for item in rows()}
        for item in rows():
            item.actions = [Action("primary", "Primary", execution_policy="plugin")]
            context.emit(item)

    def execute(self, item, action_id, argument):
        raise RuntimeError("a retired supervisor must not execute this fixture action")


class UnsupportedCatalog(Plugin):
    """Marked static catalog remains executable without preview negotiation."""

    def start(self):
        import pathlib

        self.root = pathlib.Path(
            pathlib.Path(__file__).with_name("preview-witness-directory")
            .read_text(encoding="utf-8"))
        self.pid = os.getpid()
        with (self.root / "starts").open("a", encoding="utf-8", newline="\n") as log:
            log.write(str(self.pid) + "\n")

    def build_catalog(self):
        import sys
        from crikey_sdk import Action

        # A real host-mediated action does not need to revive the catalog child.
        return [Item(
            stable_id="text", label="Publication text",
            target=sys.executable.replace("%", "%25"),
            description="Catalog detail", preview_deferred=True,
            metadata={
                "application.argument.count": "3",
                "application.argument.0": "-c",
                "application.argument.1": (
                    "import pathlib,sys; pathlib.Path(sys.argv[1]).write_text('ordinary execution')"),
                "application.argument.2": str(self.root / "ordinary-executed"),
            },
            actions=[Action("crikey.application.launch", "Launch", execution_policy="host-mediated")])]


class DeferredPublication(UnsupportedCatalog):
    """A later suggestion changes preview semantics, not selected identity."""

    def build_catalog(self):
        result = super().build_catalog()
        result[0].preview_deferred = False
        return result + [Item(
            stable_id="unmatched", label="Other catalog entry",
            target="other", preview_deferred=True)]

    def suggest(self, query, context):
        import time

        (self.root / "suggest-started").write_text(str(self.pid))
        while not (self.root / "suggest-release").exists():
            if context.cancelled:
                return
            time.sleep(0.001)
        from crikey_sdk import Action
        item = Item(
            stable_id="text", label="Publication text", target="frozen target",
            preview_deferred=True,
            actions=[Action("primary", "Primary", execution_policy="plugin")])
        if (self.root / "suggest-metadata").exists():
            item.preview_deferred = False
            item.description = "Suggestion metadata"
        context.emit(item)

    def preview(self, item, context):
        assert os.getpid() == self.pid
        with (self.root / "preview-calls").open("a", encoding="utf-8", newline="\n") as log:
            log.write(item.stable_id + "\n")
        return Preview(text=f"Publication preview from {self.pid}")


class HandoffPreview(Plugin):
    """Filesystem barriers expose real cancellation versus callback retirement."""

    def suggest(self, query, context):
        from crikey_sdk import Action
        import pathlib

        # The host declares one private, sandbox-allowed scratch directory.
        directory = pathlib.Path(__file__).with_name("preview-witness-directory")
        self.witnesses = pathlib.Path(directory.read_text(encoding="utf-8"))

        self.producer = os.getpid()
        context.emit(Item(
            stable_id="handoff", label="Handoff", target="frozen target",
            preview_deferred=True, argument_policy="optional",
            actions=[Action("primary", "Primary", execution_policy="plugin"),
                     Action("alternate", "Alternate", execution_policy="plugin")],
        ))

    def preview(self, item, context):
        import time

        root = self.witnesses
        (root / "preview-started").write_text(str(self.producer))
        while not (root / "preview-release").exists():
            if context.cancelled:
                (root / "preview-cancelled").write_text(str(self.producer))
            time.sleep(0.001)
        (root / "preview-terminal").write_text(str(self.producer))
        return Preview(text="late speculative content")

    def execute(self, item, action_id, argument):
        import json
        import time

        root = self.witnesses
        if (root / "preview-started").exists():
            assert (root / "preview-terminal").exists(), "action overlapped preview"
        with (root / "executions").open("a") as log:
            log.write(json.dumps({"pid": self.producer, "target": item.target,
                                  "action": action_id, "argument": argument}) + "\n")
        while (root / "action-hold").exists() and not (root / "action-release").exists():
            time.sleep(0.001)
