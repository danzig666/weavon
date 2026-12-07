"""Weavon for Python. It converts documents in the process, with no subprocess.

When the compiled PyO3 extension (``weavon._native``) is available, calls run
zero-copy directly in Rust with the GIL released. Otherwise, Weavon falls back
seamlessly to the ``ctypes`` C ABI backend (``libweavon_c``).

    import weavon

    html = weavon.convert("# Hello", "html", "markdown")
    doc = weavon.Document.parse("# Hello\\n\\nVisit *world*.", "markdown")
    doc.walk({"Str": lambda n: {"t": "Str", "c": n["c"].upper()}})
    out = doc.to_format("html")
"""

from __future__ import annotations

import copy as _copy
import json as _json
from typing import TYPE_CHECKING as _TYPE_CHECKING

if _TYPE_CHECKING:
    from typing import Any, Callable, Dict, List, Optional, Sequence, Union

from . import ast, compat
from ._ffi import (
    CompatMode,
    Source,
    WeavonCancelledError,
    WeavonClient,
    WeavonConvertError,
    WeavonError,
    WeavonInvalidArgError,
    WeavonLibraryNotFoundError,
    WeavonPanicError,
    WeavonTimeoutError,
    WeavonUtf8Error,
    _CtypesCancelToken,
    _decode_text,
    _timeout_ms,
    default_client,
)
from .ast import Attr, Block, Document, Inline, MetaValue, Node, Target, stringify, walk

try:
    from . import _native as _native_mod  # type: ignore[attr-defined]
except ImportError:
    _native_mod = None

__version__ = "0.3.1-tiff.1"

__all__ = [
    "__version__",
    "Attr",
    "Block",
    "CancelToken",
    "CompatMode",
    "CtypesUnsupportedOptionError",
    "Document",
    "Inline",
    "MetaValue",
    "Node",
    "Target",
    "WeavonCancelledError",
    "WeavonClient",
    "WeavonConvertError",
    "WeavonError",
    "WeavonInvalidArgError",
    "WeavonLibraryNotFoundError",
    "WeavonPanicError",
    "WeavonTimeoutError",
    "WeavonUtf8Error",
    "ast",
    "backend",
    "chunk",
    "compat",
    "convert",
    "convert_bytes",
    "default_client",
    "diff",
    "lint",
    "parse",
    "render",
    "render_bytes",
    "stringify",
    "version",
    "walk",
]

_BLOCK_TYPES = frozenset({
    "Plain", "Para", "LineBlock", "CodeBlock", "RawBlock", "BlockQuote",
    "OrderedList", "BulletList", "DefinitionList", "Header", "HorizontalRule",
    "Table", "Figure", "Div",
})
_INLINE_TYPES = frozenset({
    "Str", "Emph", "Underline", "Strong", "Strikeout", "Superscript",
    "Subscript", "SmallCaps", "Quoted", "Cite", "Code", "Space", "SoftBreak",
    "LineBreak", "Math", "RawInline", "Link", "Image", "Note", "Span",
})
_BINARY_OUTPUT_FORMATS = frozenset({"pdf", "docx", "odt", "epub", "epub2", "epub3", "pptx"})
_VALID_PDF_PRESETS = frozenset({"article", "report", "book", "letter", "resume", "slides"})
_DOC_BUSY_MSG = "Document is busy (active operation or walk in progress)"


class CtypesUnsupportedOptionError(WeavonError, NotImplementedError):
    """Raised when a native-only option is passed to the ctypes fallback backend."""


_CtypesUnsupportedOptionError = CtypesUnsupportedOptionError


def _reject_ctypes_only_options(
    *,
    read_file: Any = None,
    fetch: Any = None,
) -> None:
    if read_file is not None:
        raise CtypesUnsupportedOptionError(
            "read_file requires the native PyO3 extension (weavon._native) and is not supported on the ctypes fallback.",
            1,
        )
    if fetch is not None:
        raise CtypesUnsupportedOptionError(
            "fetch requires the native PyO3 extension (weavon._native) and is not supported on the ctypes fallback.",
            1,
        )


def backend() -> str:
    """Returns ``"native"`` when the PyO3 extension is active, else ``"ctypes"``."""
    return "native" if _native_mod is not None else "ctypes"


CancelToken: Any = _native_mod.CancelToken if _native_mod is not None else _CtypesCancelToken


def _check_not_cancelled(cancel_token: Any) -> None:
    if cancel_token is not None and cancel_token.is_cancelled():
        raise WeavonCancelledError("The conversion was cancelled.", 5)


def _emit_progress(progress: Optional[Callable[[Dict[str, Any]], None]], stage: str) -> None:
    if progress is not None:
        progress({"stage": stage, "file_index": None, "file_total": None, "message": None})


def _resolve_compat_mode(mode: CompatMode, compat_arg: Optional[Union[str, int]]) -> CompatMode:
    if compat_arg is None:
        return mode
    if isinstance(compat_arg, CompatMode):
        return compat_arg
    if isinstance(compat_arg, int) and not isinstance(compat_arg, bool):
        if compat_arg == 0:
            return CompatMode.NATIVE
        if compat_arg == 1:
            return CompatMode.PANDOC_3_14
        raise WeavonInvalidArgError(
            f"unknown mode {compat_arg}. The modes are 0 (native) and 1 (Pandoc 3.14).", 1
        )
    if isinstance(compat_arg, str):
        if compat_arg == "native":
            return CompatMode.NATIVE
        if compat_arg in ("pandoc", "pandoc-3.14", "pandoc-3.13"):
            return CompatMode.PANDOC_3_14
    raise WeavonInvalidArgError('compat must be "native", "pandoc", or "pandoc-3.14".', 1)


def _meta_value_plain(value: MetaValue) -> Any:
    if value.t == "MetaMap":
        return {k: _meta_value_plain(v) for k, v in value.c.items()}
    if value.t == "MetaList":
        return [_meta_value_plain(v) for v in value.c]
    if value.t == "MetaBool":
        return bool(value.c)
    if value.t == "MetaString":
        return str(value.c)
    return stringify(value)


def _coerce_node(value: Any, kind: type) -> Node:
    if isinstance(value, kind):
        return value
    if isinstance(value, dict):
        node = kind.from_dict(value)
        if kind is Inline and node.t not in _INLINE_TYPES:
            raise TypeError(f"expected an Inline node, got {node.t!r}")
        if kind is Block and node.t not in _BLOCK_TYPES:
            raise TypeError(f"expected a Block node, got {node.t!r}")
        return node
    raise TypeError(
        f"callback returned {value!r}. Return None, a node dict, a {kind.__name__}, or a list."
    )


def _apply_selective_walk(doc: Document, callbacks: Dict[str, Callable[[Dict[str, Any]], Any]]) -> Document:
    if not isinstance(callbacks, dict):
        raise TypeError("callbacks must be a dict mapping AST node type names to callables.")
    block_cbs: Dict[str, Callable[[Dict[str, Any]], Any]] = {}
    inline_cbs: Dict[str, Callable[[Dict[str, Any]], Any]] = {}
    any_block: Optional[Callable[[Dict[str, Any]], Any]] = None
    any_inline: Optional[Callable[[Dict[str, Any]], Any]] = None
    for key, fn in callbacks.items():
        if not isinstance(key, str):
            raise TypeError("callbacks keys must be AST node type strings.")
        if not callable(fn):
            raise TypeError(f"callback for {key!r} must be callable.")
        if key in ("Block", "block"):
            any_block = fn
        elif key in ("Inline", "inline"):
            any_inline = fn
        elif key in _BLOCK_TYPES:
            block_cbs[key] = fn
        elif key in _INLINE_TYPES:
            inline_cbs[key] = fn
        else:
            raise ValueError(f"unknown AST node type {key!r} in walk callbacks.")

    if not block_cbs and not inline_cbs and any_block is None and any_inline is None:
        return doc

    def on_block(node: Block) -> Any:
        cb = block_cbs.get(node.t) or any_block
        if cb is None:
            return None
        res = cb(node.to_dict())
        if res is None:
            return None
        if isinstance(res, (list, tuple)):
            return [_coerce_node(item, Block) for item in res]
        return _coerce_node(res, Block)

    def on_inline(node: Inline) -> Any:
        cb = inline_cbs.get(node.t) or any_inline
        if cb is None:
            return None
        res = cb(node.to_dict())
        if res is None:
            return None
        if isinstance(res, (list, tuple)):
            return [_coerce_node(item, Inline) for item in res]
        return _coerce_node(res, Inline)

    return walk(
        doc,
        block=on_block if (block_cbs or any_block is not None) else None,
        inline=on_inline if (inline_cbs or any_inline is not None) else None,
    )


class _NativeDocument(Document):
    """Zero-copy ``Document`` backed directly by a Rust ``Arc<Mutex<Pandoc>>``."""

    def __init__(self, inner: Any) -> None:
        # Intentionally do not invoke ast.Document.__init__ so no JSON parsing occurs
        # and ``self.meta`` resolves to the ``meta()`` method below.
        self._inner = inner

    def to_format(
        self,
        to: str,
        *,
        compat: Union[str, int] = "native",
        standalone: bool = False,
        math: str = "mathml",
        toc: bool = False,
        cancel_token: Any = None,
        progress: Any = None,
        read_file: Any = None,
        fetch: Any = None,
    ) -> Union[str, bytes]:
        return self._inner.to_format(
            to,
            compat=compat,
            standalone=standalone,
            math=math,
            toc=toc,
            cancel_token=cancel_token,
            progress=progress,
            read_file=read_file,
            fetch=fetch,
        )

    def to_pdf(
        self,
        *,
        preset: Optional[str] = None,
        standard: Optional[Union[str, Sequence[str]]] = None,
        css: Optional[str] = None,
        cancel_token: Any = None,
        progress: Any = None,
        read_file: Any = None,
        fetch: Any = None,
    ) -> bytes:
        return self._inner.to_pdf(
            preset=preset,
            standard=standard,
            css=css,
            cancel_token=cancel_token,
            progress=progress,
            read_file=read_file,
            fetch=fetch,
        )

    def to_json(self) -> str:
        return self._inner.to_json()

    def to_dict(self) -> Dict[str, Any]:
        """Returns the Pandoc JSON AST of this document as a Python ``dict``."""
        return _json.loads(self.to_json())

    def blocks_len(self) -> int:
        return self._inner.blocks_len()

    def meta(self) -> Dict[str, Any]:  # type: ignore[override]
        return self._inner.meta()

    def walk(self, callbacks: Dict[str, Callable[[Dict[str, Any]], Any]]) -> "_NativeDocument":
        self._inner.walk(callbacks)
        return self

    def chunks(
        self,
        *,
        max_tokens: int = 512,
        overlap: int = 0,
        clean: bool = False,
        cancel_token: Any = None,
        progress: Any = None,
    ) -> List[Dict[str, Any]]:
        return self._inner.chunks(
            max_tokens=max_tokens,
            overlap=overlap,
            clean=clean,
            cancel_token=cancel_token,
            progress=progress,
        )

    def lint(
        self,
        *,
        format: str = "json",
        cancel_token: Any = None,
        progress: Any = None,
    ) -> Any:
        return self._inner.lint(
            format=format,
            cancel_token=cancel_token,
            progress=progress,
        )


class _CtypesDocument(Document):
    """Fallback ``Document`` implementing the managed document API over ``ctypes``."""

    def __init__(self, doc: Document) -> None:
        # Store the underlying ast.Document without overwriting ``meta()`` method.
        self._doc = doc
        self._busy = False

    def _check_not_busy(self) -> None:
        if self._busy:
            raise WeavonConvertError(_DOC_BUSY_MSG, 2)

    def to_format(
        self,
        to: str,
        *,
        compat: Union[str, int] = "native",
        standalone: bool = False,
        math: str = "mathml",
        toc: bool = False,
        cancel_token: Any = None,
        progress: Any = None,
        read_file: Any = None,
        fetch: Any = None,
    ) -> Union[str, bytes]:
        self._check_not_busy()
        _reject_ctypes_only_options(
            read_file=read_file,
            fetch=fetch,
        )
        _check_not_cancelled(cancel_token)
        _emit_progress(progress, "write")
        mode = _resolve_compat_mode(CompatMode.NATIVE, compat)
        data = default_client().render_bytes(
            self._doc,
            to,
            mode=mode,
            standalone=standalone,
            math=math,
            toc=toc,
            cancel_token=cancel_token,
        )
        _check_not_cancelled(cancel_token)
        base = to.split("+", 1)[0].split("-", 1)[0].lower()
        if base in _BINARY_OUTPUT_FORMATS:
            return data
        try:
            return data.decode("utf-8")
        except UnicodeDecodeError:
            return data

    def to_pdf(
        self,
        *,
        preset: Optional[str] = None,
        standard: Optional[Union[str, Sequence[str]]] = None,
        css: Optional[str] = None,
        cancel_token: Any = None,
        progress: Any = None,
        read_file: Any = None,
        fetch: Any = None,
    ) -> bytes:
        self._check_not_busy()
        _reject_ctypes_only_options(read_file=read_file, fetch=fetch)
        if preset is not None and (not isinstance(preset, str) or preset not in _VALID_PDF_PRESETS):
            raise WeavonInvalidArgError(
                f"unknown PDF preset '{preset}'. Use article, report, book, letter, resume or slides.",
                1,
            )
        _check_not_cancelled(cancel_token)
        _emit_progress(progress, "layout")
        target = self._doc
        if preset is not None or standard is not None or css is not None:
            target = _copy.deepcopy(self._doc)
            if preset is not None:
                target.meta["pdf-preset"] = MetaValue("MetaString", preset)
            if standard is not None:
                if isinstance(standard, str):
                    target.meta["pdf-standard"] = MetaValue("MetaString", standard)
                else:
                    target.meta["pdf-standard"] = MetaValue(
                        "MetaList", [MetaValue("MetaString", s) for s in standard]
                    )
            if css is not None:
                target.meta["pdf-css"] = MetaValue("MetaString", css)
        _emit_progress(progress, "write")
        pdf = default_client().render_bytes(
            target, "pdf", mode=CompatMode.NATIVE, cancel_token=cancel_token
        )
        _check_not_cancelled(cancel_token)
        return pdf

    def to_json(self) -> str:
        self._check_not_busy()
        return self._doc.to_json()

    def to_dict(self) -> Dict[str, Any]:
        """Returns the Pandoc JSON AST of this document as a Python ``dict``."""
        self._check_not_busy()
        return self._doc.to_dict()

    def blocks_len(self) -> int:
        self._check_not_busy()
        return len(self._doc.blocks)

    def meta(self) -> Dict[str, Any]:  # type: ignore[override]
        self._check_not_busy()
        return {k: _meta_value_plain(v) for k, v in self._doc.meta.items()}

    def walk(self, callbacks: Dict[str, Callable[[Dict[str, Any]], Any]]) -> "_CtypesDocument":
        self._check_not_busy()
        self._busy = True
        try:
            self._doc = _apply_selective_walk(self._doc, callbacks)
        finally:
            self._busy = False
        return self

    def chunks(
        self,
        *,
        max_tokens: int = 512,
        overlap: int = 0,
        clean: bool = False,
        cancel_token: Any = None,
        progress: Any = None,
    ) -> List[Dict[str, Any]]:
        self._check_not_busy()
        _check_not_cancelled(cancel_token)
        _emit_progress(progress, "chunk")
        return default_client().chunk(
            self._doc.to_json(),
            "json",
            max_tokens=max_tokens,
            overlap_tokens=overlap,
            clean=clean,
        )

    def lint(
        self,
        *,
        format: str = "json",
        cancel_token: Any = None,
        progress: Any = None,
    ) -> Any:
        self._check_not_busy()
        _check_not_cancelled(cancel_token)
        _emit_progress(progress, "lint")
        return default_client().lint(self._doc.to_json(), "json", format=format)


def _parse_managed_document(
    data: Source,
    from_format: Optional[str] = None,
    *,
    compat: Union[str, int] = "native",
    standalone: bool = False,
    main_content: bool = False,
    clean: bool = False,
    base_url: Optional[str] = None,
    cancel_token: Any = None,
    progress: Any = None,
    read_file: Any = None,
    fetch: Any = None,
) -> Document:
    if _native_mod is not None:
        inner = _native_mod.Document.parse(
            data,
            from_format,
            compat=compat,
            standalone=standalone,
            main_content=main_content,
            clean=clean,
            base_url=base_url,
            cancel_token=cancel_token,
            progress=progress,
            read_file=read_file,
            fetch=fetch,
        )
        return _NativeDocument(inner)

    _reject_ctypes_only_options(
        read_file=read_file,
        fetch=fetch,
    )
    _check_not_cancelled(cancel_token)
    _emit_progress(progress, "read")
    mode = _resolve_compat_mode(CompatMode.NATIVE, compat)
    ast_doc = default_client().parse(
        data,
        from_format,
        mode=mode,
        main_content=main_content,
        clean=clean,
        base_url=base_url,
        standalone=standalone,
        cancel_token=cancel_token,
    )
    _check_not_cancelled(cancel_token)
    return _CtypesDocument(ast_doc)


def version() -> str:
    """Returns the Weavon version, for example ``"0.3.0"``."""
    if _native_mod is not None:
        return _native_mod.version()
    return default_client().version()


def convert(
    source: Source,
    to_format: str,
    from_format: Optional[str] = None,
    *,
    mode: CompatMode = CompatMode.NATIVE,
    compat: Optional[Union[str, int]] = None,
    standalone: bool = False,
    math: str = "mathml",
    toc: bool = False,
    main_content: bool = False,
    clean: bool = False,
    base_url: Optional[str] = None,
    timeout_ms: int = 0,
    cancel_token: Any = None,
    progress: Any = None,
    read_file: Any = None,
    fetch: Any = None,
) -> str:
    """Converts a document and returns the output text. See ``WeavonClient.convert``."""
    _timeout_ms(timeout_ms)
    if _native_mod is not None:
        effective = compat if compat is not None else int(mode)
        out = _native_mod.convert(
            source,
            to_format,
            from_format,
            compat=effective,
            standalone=standalone,
            math=math,
            toc=toc,
            main_content=main_content,
            clean=clean,
            base_url=base_url,
            timeout_ms=timeout_ms,
            cancel_token=cancel_token,
            progress=progress,
            read_file=read_file,
            fetch=fetch,
        )
        if isinstance(out, bytes):
            raise WeavonInvalidArgError(
                f"The {to_format!r} output is binary. Use convert_bytes for binary output.", 1
            )
        return out

    _reject_ctypes_only_options(
        read_file=read_file,
        fetch=fetch,
    )
    _check_not_cancelled(cancel_token)
    _emit_progress(progress, "read")
    resolved_mode = _resolve_compat_mode(mode, compat)
    result = default_client().convert(
        source,
        to_format,
        from_format,
        mode=resolved_mode,
        main_content=main_content,
        clean=clean,
        base_url=base_url,
        standalone=standalone,
        math=math,
        toc=toc,
        timeout_ms=timeout_ms,
        cancel_token=cancel_token,
    )
    _emit_progress(progress, "write")
    _check_not_cancelled(cancel_token)
    return result


def convert_bytes(
    source: Source,
    to_format: str,
    from_format: Optional[str] = None,
    *,
    mode: CompatMode = CompatMode.NATIVE,
    compat: Optional[Union[str, int]] = None,
    standalone: bool = False,
    math: str = "mathml",
    toc: bool = False,
    main_content: bool = False,
    clean: bool = False,
    base_url: Optional[str] = None,
    timeout_ms: int = 0,
    cancel_token: Any = None,
    progress: Any = None,
    read_file: Any = None,
    fetch: Any = None,
) -> bytes:
    """Converts a document and returns the output bytes. See ``WeavonClient.convert_bytes``."""
    _timeout_ms(timeout_ms)
    if _native_mod is not None:
        effective = compat if compat is not None else int(mode)
        return _native_mod.convert_bytes(
            source,
            to_format,
            from_format,
            compat=effective,
            standalone=standalone,
            math=math,
            toc=toc,
            main_content=main_content,
            clean=clean,
            base_url=base_url,
            timeout_ms=timeout_ms,
            cancel_token=cancel_token,
            progress=progress,
            read_file=read_file,
            fetch=fetch,
        )

    _reject_ctypes_only_options(
        read_file=read_file,
        fetch=fetch,
    )
    _check_not_cancelled(cancel_token)
    _emit_progress(progress, "read")
    resolved_mode = _resolve_compat_mode(mode, compat)
    result = default_client().convert_bytes(
        source,
        to_format,
        from_format,
        mode=resolved_mode,
        main_content=main_content,
        clean=clean,
        base_url=base_url,
        standalone=standalone,
        math=math,
        toc=toc,
        timeout_ms=timeout_ms,
        cancel_token=cancel_token,
    )
    _emit_progress(progress, "write")
    _check_not_cancelled(cancel_token)
    return result


def diff(
    old: Source,
    new: Source,
    to_format: str = "criticmarkup",
    *,
    old_format: Optional[str] = None,
    new_format: Optional[str] = None,
    author: Optional[str] = None,
    cancel_token: Any = None,
    progress: Any = None,
) -> Union[str, bytes]:
    """Compares two documents. See ``WeavonClient.diff``."""
    if _native_mod is not None:
        return _native_mod.diff(
            old,
            new,
            to_format,
            old_format=old_format,
            new_format=new_format,
            author=author,
            cancel_token=cancel_token,
            progress=progress,
        )

    _check_not_cancelled(cancel_token)
    _emit_progress(progress, "diff")
    result = default_client().diff(
        old, new, to_format, old_format=old_format, new_format=new_format, author=author
    )
    _check_not_cancelled(cancel_token)
    return result


def chunk(
    source: Source,
    from_format: Optional[str] = None,
    *,
    max_tokens: int = 512,
    overlap_tokens: int = 64,
    overlap: Optional[int] = None,
    main_content: bool = False,
    clean: bool = False,
    cancel_token: Any = None,
    progress: Any = None,
) -> List[Dict[str, Any]]:
    """Splits a document into chunks for retrieval. See ``WeavonClient.chunk``."""
    if _native_mod is not None:
        return _native_mod.chunk(
            source,
            from_format,
            max_tokens=max_tokens,
            overlap_tokens=overlap_tokens if overlap is None else overlap,
            main_content=main_content,
            clean=clean,
            cancel_token=cancel_token,
            progress=progress,
        )

    _check_not_cancelled(cancel_token)
    _emit_progress(progress, "chunk")
    return default_client().chunk(
        source,
        from_format,
        max_tokens=max_tokens,
        overlap_tokens=overlap_tokens if overlap is None else overlap,
        main_content=main_content,
        clean=clean,
    )


def lint(
    source: Source,
    from_format: Optional[str] = None,
    *,
    format: str = "json",
    cancel_token: Any = None,
    progress: Any = None,
) -> Any:
    """Checks a document. See ``WeavonClient.lint``."""
    if _native_mod is not None:
        return _native_mod.lint(
            source,
            from_format,
            format=format,
            cancel_token=cancel_token,
            progress=progress,
        )

    _check_not_cancelled(cancel_token)
    _emit_progress(progress, "lint")
    return default_client().lint(source, from_format, format=format)


def parse(
    source: Source,
    from_format: Optional[str] = None,
    *,
    mode: CompatMode = CompatMode.NATIVE,
    main_content: bool = False,
    clean: bool = False,
    base_url: Optional[str] = None,
) -> Document:
    """Reads a document into a typed ``Document``. See ``WeavonClient.parse``."""
    if _native_mod is not None:
        raw = convert_bytes(
            source,
            "json",
            from_format,
            mode=mode,
            main_content=main_content,
            clean=clean,
            base_url=base_url,
        )
        return Document.from_json(raw)
    return default_client().parse(
        source,
        from_format,
        mode=mode,
        main_content=main_content,
        clean=clean,
        base_url=base_url,
    )


def render_bytes(doc: Document, to_format: str, *, mode: CompatMode = CompatMode.NATIVE) -> bytes:
    """Writes a ``Document`` and returns the output bytes. See ``WeavonClient.render_bytes``."""
    if isinstance(doc, _NativeDocument):
        out = doc._inner.to_format(to_format, compat=int(mode))
        return out if isinstance(out, bytes) else out.encode("utf-8")
    if isinstance(doc, _CtypesDocument):
        return default_client().render_bytes(doc._doc, to_format, mode=mode)
    if not isinstance(doc, Document):
        raise WeavonInvalidArgError(
            f"doc must be a Document, not {type(doc).__name__}.", 1
        )
    if _native_mod is not None:
        return convert_bytes(doc.to_json(), to_format, "json", mode=mode)
    return default_client().render_bytes(doc, to_format, mode=mode)


def render(doc: Document, to_format: str, *, mode: CompatMode = CompatMode.NATIVE) -> str:
    """Writes a ``Document`` and returns the output text. See ``WeavonClient.render``."""
    if isinstance(doc, _NativeDocument):
        out = doc._inner.to_format(to_format, compat=int(mode))
        if isinstance(out, bytes):
            raise WeavonInvalidArgError(
                f"The {to_format!r} output is binary. Use render_bytes for binary output.", 1
            )
        return out
    return _decode_text(render_bytes(doc, to_format, mode=mode), to_format, "render_bytes")


del annotations, _TYPE_CHECKING
