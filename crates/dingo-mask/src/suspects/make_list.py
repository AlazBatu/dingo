#!/usr/bin/env python3
"""Makes turkish.txt out of the lexicon of Zemberek.

    make_list.py ZEMBEREK/morphology/src/main/resources/tr turkish.txt

One root in a line, then what `endings.rs` needs to know about it:

    -   a verb, without its -mek or -mak
    .   takes no endings
    ~   the last letter is soft before a vowel: kitap, kitabı
    ^   takes the endings of a front vowel although it has a back one: saat, saati
    +   ends in the possessive already: balköpüğü, balköpüğünü

and after a space the stem that stands before a vowel, if it is another one: burun, burnu.
"""

import re
import sys
from pathlib import Path

NOTICE = """\
# From the lexicon of Zemberek-NLP, https://github.com/ahmetaa/zemberek-nlp, commit 62ed4bdf4484.
# Copyright 2018 Ahmet A. Akın, Mehmet D. Akın. Licensed under the Apache License, Version 2.0.
# Changed by Dingo: other format, selected entries. Made with make_list.py; do not edit by hand.
"""
VOWELS = set("aeıioöuü")
PLAIN = str.maketrans("âîû", "aiu")
WITHOUT_ENDINGS = {"Conj", "Postp", "Interj", "Det", "Dup", "Ques"}
SKIPPED = {"Punc", "Abbrv", "Prop"}


def lower(text):
    return text.replace("I", "ı").replace("İ", "i").lower().translate(PLAIN)


def entries(path):
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        word, _, data = line.partition("[")
        fields = dict(
            (key.strip(), {one.strip() for one in value.split(",")})
            for key, _, value in (part.partition(":") for part in data.rstrip("] ").split(";"))
        )
        yield word.strip(), fields.get("P", set()), fields.get("A", set())


def root(word, kinds, attributes):
    """The line for one entry of the lexicon, or None."""
    word = lower(word)
    if kinds & SKIPPED or not word.isalpha():
        return None
    verb = not kinds and re.search("(mek|mak)$", word) is not None and len(word) > 4
    stem = word[:-3] if verb else word
    flags, before_vowel = "-" if verb else "", ""
    if kinds & WITHOUT_ENDINGS:
        return stem + "."
    if "CompoundP3sg" in attributes:
        return stem + "+"
    if "InverseHarmony" in attributes:
        flags += "^"
    syllables = sum(letter in VOWELS for letter in stem)
    if "LastVowelDrop" in attributes:
        before_vowel = stem[:-2] + stem[-1]
    elif "Doubling" in attributes:
        soft = {"p": "b", "t": "d", "ç": "c"} if "Voicing" in attributes else {}
        before_vowel = stem[:-1] + soft.get(stem[-1], stem[-1]) * 2
    elif "Voicing" in attributes or (
        not verb
        and "NoVoicing" not in attributes
        and "InverseHarmony" not in attributes
        and (syllables > 1 and stem[-1] in "pçtk" or stem.endswith("nk"))
    ):
        flags += "~"
    return stem + flags + (" " + before_vowel if before_vowel else "")


def main():
    source, target = Path(sys.argv[1]), Path(sys.argv[2])
    words = {
        root(*entry)
        for name in ("master-dictionary.dict", "non-tdk.dict")
        for entry in entries(source / name)
    } - {None}
    lines = [NOTICE + "# The signs after a root are explained there.", *sorted(words)]
    target.write_text("\n".join(lines) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
