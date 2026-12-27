#!/usr/bin/env python3
"""Makes names.txt: the first names and family names that several citizens of Turkey have.

    curl -H 'Accept: text/csv' https://query.wikidata.org/sparql -o people.csv --data-urlencode \\
      'query=SELECT ?l WHERE { ?h wdt:P27 wd:Q43; wdt:P31 wd:Q5; rdfs:label ?l. FILTER(LANG(?l)="tr") }'
    make_names.py people.csv names.txt
"""

import collections
import csv
import sys
import textwrap

LEAST = 4  # people with that name; below it are pen names and mistakes
LEAST_FIRST = 10  # people with that first name, for the mark
NOTICE = """\
# First names and family names that at least four people in Wikidata have who are citizens of Turkey.
# A * marks the first names of ten or more. Those are asked about in small letters as well.
# Wikidata is in the public domain (CC0 1.0). Made with make_names.py; do not edit by hand.
"""


def lower(text):
    text = text.replace("I", "ı").replace("İ", "i").lower()
    return text.translate(str.maketrans("âîû", "aiu"))


def main():
    count, first = collections.Counter(), collections.Counter()
    with open(sys.argv[1], encoding="utf-8", newline="") as file:
        for row in csv.DictReader(file):
            words = lower(row["l"]).split()
            if len(words) > 1:
                first[words[0]] += 1
                count.update({word for word in words if word.isalpha() and len(word) > 2})
    names = sorted(name for name, people in count.items() if people >= LEAST)
    names = [name + "*" * (first[name] >= LEAST_FIRST) for name in names]
    lines = textwrap.wrap(" ".join(names), 98)
    with open(sys.argv[2], "w", encoding="utf-8") as file:
        file.write(NOTICE + "\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
