#!/usr/bin/env python3
"""Anchor drift check for formal/ci/anchors.tsv.

Each row pins the code a model abstracts: model, path (repo-relative), lines A-B, sha256 of the
normalized lines, cited_at (the commit the lines were reviewed at), note.
Normalization: strip each line, drop empty lines, join with '\\n'.

  anchors.py check            verify rows against the checked-out tree; exit 1 on drift
  anchors.py update           after a human re-review: re-anchor in-scope rows to the tree
                              (moved blocks get new line numbers, changed blocks get a new hash),
                              cited_at := HEAD
  anchors.py seed             fill sha256 '-' rows from `git show cited_at:path`

Scope: a row applies when cited_at is an ancestor of HEAD (the tree descends from the reviewed
code). Rows cited on another line of history print N/A. An unknown cited_at is a failure (a
shallow clone cannot decide scope: fetch full history).
Output lines: anchor<TAB>model<TAB>path:lines<TAB>verdict<TAB>detail
"""
import hashlib, os, subprocess, sys

here = os.path.dirname(os.path.abspath(__file__))
root = subprocess.run(['git', '-C', here, 'rev-parse', '--show-toplevel'], capture_output=True, text=True).stdout.strip()
TSV = os.path.join(here, 'anchors.tsv')


def git(*a):
    return subprocess.run(['git', '-C', root, *a], capture_output=True, text=True)


def norm(lines):
    return '\n'.join(l.strip() for l in lines if l.strip())


def h(lines):
    return hashlib.sha256(norm(lines).encode()).hexdigest()


def rng(s):
    a, b = s.split('-')
    return int(a), int(b)


def load():
    rows = [l.rstrip('\n').split('\t') for l in open(TSV) if l.strip()]
    return rows[0], rows[1:]


def save(head, rows):
    with open(TSV, 'w') as f:
        for r in [head] + rows:
            f.write('\t'.join(r) + '\n')


def scope(sha, cache={}):
    if sha not in cache:
        if git('cat-file', '-e', sha + '^{commit}').returncode != 0:
            cache[sha] = 'unknown'
        else:
            cache[sha] = 'in' if git('merge-base', '--is-ancestor', sha, 'HEAD').returncode == 0 else 'out'
    return cache[sha]


def find(lines, n, want):
    for i in range(0, max(len(lines) - n + 1, 0)):
        if h(lines[i:i + n]) == want:
            return i + 1
    return None


def source_digest(revision, path, first, last):
    source = git('show', f'{revision}:{path}')
    lines = source.stdout.splitlines()
    if source.returncode != 0 or not 1 <= first <= last <= len(lines):
        return None
    return h(lines[first - 1:last])


def tree_lines(path):
    p = os.path.join(root, path)
    if not os.path.exists(p):
        return None
    return open(p, errors='replace').read().splitlines()


def main(mode):
    head, rows = load()
    bad = 0
    headsha = git('rev-parse', '--short=9', 'HEAD').stdout.strip()
    for r in rows:
        model, path, lines, digest, cited, note = (r + [''] * 6)[:6]
        a, b = rng(lines)
        tag = f'{path}:{lines}'
        if mode == 'seed':
            if digest == '-':
                value = source_digest(cited, path, a, b)
                if value is None:
                    print(f'anchor\t{model}\t{tag}\tERROR\tcannot read at {cited}'); bad += 1; continue
                r[3] = value
            continue
        sc = scope(cited)
        if sc == 'out':
            print(f'anchor\t{model}\t{tag}\tN/A\tcited at {cited}, not an ancestor of HEAD'); continue
        if sc == 'unknown':
            print(f'anchor\t{model}\t{tag}\tFAIL\tcited_at {cited} not in this clone (fetch full history)'); bad += 1; continue
        tl = tree_lines(path)
        if tl is None:
            verdict, detail, new = 'FAIL', f'file gone; re-review model {model}', None
        elif 1 <= a <= b <= len(tl) and h(tl[a - 1:b]) == digest:
            if source_digest(cited, path, a, b) == digest:
                verdict, detail, new = 'OK', f'cited at {cited}', None
            else:
                verdict, detail, new = 'FAIL', f'citation mismatch at {cited}, re-review model {model}', lines
        else:
            at = find(tl, b - a + 1, digest)
            if at:
                new = f'{at}-{at + b - a}'
                verdict, detail = 'FAIL', f'moved to {new}; re-review model {model}'
            else:
                new = lines
                verdict, detail = 'FAIL', f'text changed; re-review model {model}'
        if mode == 'update' and verdict == 'FAIL' and tl is not None:
            na, nb = rng(new)
            value = source_digest(headsha, path, na, nb)
            if value is None or value != h(tl[na - 1:nb]):
                detail = f'commit reviewed source before citing {headsha}'
            else:
                r[2], r[3], r[4] = new, value, headsha
                verdict, detail = 'UPDATED', f'{detail.split(";")[0]}; cited_at {headsha}'
        if verdict == 'FAIL':
            bad += 1
        print(f'anchor\t{model}\t{tag}\t{verdict}\t{detail}')
    if mode in ('seed', 'update'):
        save(head, rows)
        return 0 if bad == 0 else 1
    return 1 if bad else 0


if __name__ == '__main__':
    m = sys.argv[1] if len(sys.argv) > 1 else 'check'
    if m not in ('check', 'update', 'seed'):
        sys.exit(__doc__)
    sys.exit(main(m))
