"""Quote-aware shell tokenization helpers for daemon-spawn-guard.

This is deliberately small and lexical: enough shell quoting to know
whether `$`/`~` are active at the current lexical level, not a shell parser.
"""
import re

ASSIGN = re.compile(r"^([A-Za-z_]\w*)=(.*)$")


def clean_redirections(toks):
    """Remove shell redirection tokens and their targets."""
    out = []
    skip = False
    exact_with_target = {">", ">>", "<", "&>", "&>>"}
    for t in toks:
        if skip:
            skip = False
            continue
        m = re.fullmatch(r"(\d*)(>>?|<|>&\d*|<&\d*|&>>?)(.*)", t)
        if m:
            op, attached = m.group(2), m.group(3)
            if not attached and (op in exact_with_target or re.fullmatch(r"\d*", t)):
                skip = True
            continue
        out.append(t)
    return out


class ShellToken(str):
    """Token text plus an expansion-aware view of the same length.

    `expansion` replaces `$`/`~` by NUL when shell quoting or escaping makes
    them literal at this lexical level. NUL cannot occur in shell text, so
    downstream resolution only expands dollars that are truly active while
    nested shells can still receive the plain `str` text unchanged.
    """

    def __new__(cls, text, expansion):
        obj = str.__new__(cls, text)
        obj.expansion = expansion
        return obj


def shell_tokenize(segment):
    """Small quote-aware lexer for the shell subset scanned by this hook.

    shlex strips quoting without preserving whether a `$`/`~` was active.
    That loss is unsound here: a single-quoted variable must stay a literal,
    cwd-dependent path instead of being resolved as a proof of isolation.
    """
    tokens = []
    buf = []
    exp = []
    quote = None
    started = False
    i = 0
    n = len(segment)

    def append(c, expansion_active=True):
        buf.append(c)
        if c in "$~" and not expansion_active:
            exp.append("\0")
        else:
            exp.append(c)

    def finish():
        nonlocal buf, exp, started
        if started or buf:
            tokens.append(ShellToken("".join(buf), "".join(exp)))
        buf = []
        exp = []
        started = False

    while i < n:
        c = segment[i]
        if quote == "'":
            if c == "'":
                quote = None
            else:
                append(c, expansion_active=False)
            i += 1
            continue
        if c == "\\":
            started = True
            if i + 1 >= n:
                append(c, expansion_active=False)
                i += 1
                continue
            nxt = segment[i + 1]
            if quote == '"' and nxt not in '$`"\\\n':
                append(c)
                i += 1
                continue
            if nxt == "\n":
                i += 2
                continue
            append(nxt, expansion_active=False)
            i += 2
            continue
        if quote == '"':
            if c == '"':
                quote = None
            else:
                append(c, expansion_active=(c == "$"))
            i += 1
            continue

        # Unquoted text.
        if c in " \t":
            finish()
            i += 1
            continue
        if c in "'\"":
            started = True
            quote = c
            i += 1
            continue
        started = True
        if c == "~":
            active = len(buf) == 0 or (buf and buf[-1] in "=:")
            append(c, expansion_active=active)
        else:
            append(c, expansion_active=True)
        i += 1

    if quote is not None:
        return []
    finish()
    return clean_redirections(tokens)


def assignment(token):
    text = str(token)
    m = ASSIGN.fullmatch(text)
    if not m:
        return None
    expansion = getattr(token, "expansion", text)
    prefix = len(m.group(1)) + 1
    return m.group(1), expansion[prefix:]
