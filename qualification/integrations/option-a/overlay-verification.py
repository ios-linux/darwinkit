"""Permit the two runner-built Kotlin jars in the disposable checkout only."""
import hashlib
import os
from pathlib import Path
import xml.etree.ElementTree as ET

version = os.environ["KOTLIN_VERSION"]
repo = Path(os.environ["XTOOL_WORK"]) / "maven/org/jetbrains/kotlin"
for path in map(Path, ["gradle/verification-metadata.xml", "convention-plugins/gradle/verification-metadata.xml"]):
    if not path.is_file():
        continue
    tree = ET.parse(path)
    ns = tree.getroot().tag.partition("}")[0] + "}"
    ET.register_namespace("", ns[1:-1])
    for component in tree.iter(ns + "component"):
        name = component.get("name")
        if name not in ("kotlin-native-utils", "kotlin-compiler-embeddable") or component.get("group") != "org.jetbrains.kotlin" or component.get("version") != version:
            continue
        jar = f"{name}-{version}.jar"
        artifact = component.find(f"{ns}artifact[@name='{jar}']")
        if artifact is None:
            continue
        original = artifact.find(ns + "sha256")
        if original is None:
            raise ValueError(f"Missing upstream SHA-256 for {jar}")
        digest = hashlib.sha256((repo / name / version / jar).read_bytes()).hexdigest()
        ET.SubElement(original, ns + "also-trust", value=digest)
    tree.write(path, encoding="UTF-8", xml_declaration=True)
