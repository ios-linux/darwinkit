"""Run on Ubuntu Actions against four pinned checkouts and real Linux binaries."""
from dataclasses import dataclass
from io import BytesIO
import json
import os
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

from PIL import Image
from catalog_resources import compile_resources, merge_plist, publish, verify_inputs

HERE = Path(__file__).resolve().parent
APPS = {"kirabot": ("app/ios/Kira", "17.0"), "nativecmpkit": ("sample/ios/NativeCmpKit", "18.5"),
        "parlor": ("iosApp/iosApp", "16.0"), "passvault": ("iosApp/iosApp", "18.5")}
CAR_APPEARANCE = 7
CAR_IDENTIFIER = 17


def read_car(data):
    """Decode the CAR's logical facet names and appearance-keyed renditions."""
    def be(pos):
        return struct.unpack_from(">I", data, pos)[0]

    def block(i):
        pos, length = struct.unpack_from(">II", data, be(16) + 4 + 8 * i)
        if pos + length > len(data):
            raise ValueError("Invalid BOM block extent")
        return data[pos:pos + length]

    variables = {}
    pos = be(24) + 4
    for _ in range(be(be(24))):
        index, size = struct.unpack_from(">IB", data, pos)
        variables[data[pos + 5:pos + 5 + size]] = block(index)
        pos += 5 + size

    def leaves(name):
        tree = variables[name]
        if tree[:4] != b"tree":
            raise ValueError(f"Invalid BOM tree: {name}")
        page, = struct.unpack_from(">I", tree, 8)
        seen = set()
        while page:
            if page in seen:
                raise ValueError(f"Cyclic BOM tree: {name}")
            seen.add(page)
            node = block(page)
            leaf, pairs, following = struct.unpack_from(">HHI", node)
            if not leaf:
                page, = struct.unpack_from(">I", node, 12)
                continue
            for i in range(pairs):
                value, key = struct.unpack_from(">II", node, 12 + 8 * i)
                yield block(key), block(value)
            page = following

    # FACETKEYS stores logical names separately from CSI names (which can be source filenames).
    # Each facet value begins with a 6-byte header and then (attribute, token) pairs.
    facets = {}
    for key, value in leaves(b"FACETKEYS"):
        name = key.split(b"\0", 1)[0].decode()
        count, = struct.unpack_from("<H", value, 4)
        tokens = dict(struct.unpack_from("<HH", value, 6 + 4 * i) for i in range(count))
        facets[name] = tokens[CAR_IDENTIFIER]

    fmt = variables[b"KEYFORMAT"]
    count, = struct.unpack_from("<I", fmt, 8)
    attrs = struct.unpack_from(f"<{count}I", fmt, 12)
    rows = []
    for key, csi in leaves(b"RENDITIONS"):
        if csi[:4] != b"ISTC":
            raise ValueError("Invalid CSI header")
        tokens = dict(zip(attrs, struct.unpack_from(f"<{count}H", key)))
        rows.append((csi[40:168].split(b"\0", 1)[0].decode(), tokens, csi))
    return facets, rows


@dataclass(frozen=True)
class NibRef:
    index: int


class NibArchive:
    """Decode the object, key, value and class tables emitted by x86sim's nib.rs."""

    def __init__(self, data):
        if data[:10] != b"NIBArchive":
            raise ValueError("Invalid NIBArchive header")
        _, _, obj_count, obj_at, key_count, key_at, val_count, val_at, cls_count, cls_at = (
            struct.unpack_from("<10I", data, 10)
        )
        if not 50 <= obj_at <= key_at <= val_at <= cls_at <= len(data):
            raise ValueError("Invalid NIBArchive table offsets")

        def take(size):
            value = table.read(size)
            if len(value) != size:
                raise ValueError("Truncated NIBArchive table")
            return value

        def varint():
            value = 0
            # The terminal byte has its high bit set.
            for shift in range(0, 64, 7):
                byte = take(1)[0]
                value |= (byte & 0x7F) << shift
                if byte & 0x80:
                    return value
            raise ValueError("Invalid NIBArchive varint")

        table = BytesIO(data[key_at:val_at])
        keys = [take(varint()).decode() for _ in range(key_count)]
        table = BytesIO(data[cls_at:])
        classes = []
        for _ in range(cls_count):
            name_size = varint()
            take(4 * varint())  # Class extras, including superclass indices.
            classes.append(take(name_size).removesuffix(b"\0").decode())

        table = BytesIO(data[val_at:cls_at])
        values = []
        number_formats = {0: "<b", 1: "<h", 2: "<i", 3: "<q", 6: "<f", 7: "<d"}
        for _ in range(val_count):
            key = keys[varint()]
            tag = take(1)[0]
            if tag in number_formats:
                fmt = number_formats[tag]
                value, = struct.unpack(fmt, take(struct.calcsize(fmt)))
            elif tag in (4, 5, 9):
                value = {4: True, 5: False, 9: None}[tag]
            elif tag == 8:
                value = take(varint())
            elif tag == 10:
                index, = struct.unpack("<I", take(4))
                if index >= obj_count:
                    raise ValueError("Invalid NIBArchive object reference")
                value = NibRef(index)
            else:
                raise ValueError(f"Unknown NIBArchive value tag: {tag}")
            values.append((key, value))

        table = BytesIO(data[obj_at:key_at])
        self.objects = []
        for _ in range(obj_count):
            cls, start, count = varint(), varint(), varint()
            if start + count > len(values):
                raise ValueError("Invalid NIBArchive object value range")
            self.objects.append((classes[cls], values[start:start + count]))

    def fields(self, ref, expected_class):
        cls, values = self.objects[ref.index]
        if cls != expected_class:
            raise ValueError(f"Expected NIBArchive {expected_class}, found {cls}")
        return dict(values)

    def items(self, ref):
        cls, values = self.objects[ref.index]
        if cls not in ("NSArray", "NSMutableArray"):
            raise ValueError(f"Expected NIBArchive array, found {cls}")
        # Unlike object fields, array elements repeat the same key.
        return [value for key, value in values if key == "UINibEncoderEmptyKey"]

    def string(self, ref):
        return self.fields(ref, "NSString")["NS.bytes"].decode()


class ResourceTests(unittest.TestCase):
    def test_metadata_conflict(self):
        with self.assertRaises(ValueError):
            merge_plist({"CFBundleIcons": {}}, {"CFBundleIcons": {"other": 1}})

    def test_case_collision_before_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            src, dst = Path(tmp, "stage"), Path(tmp, "resources")
            src.mkdir()
            dst.mkdir()
            (src / "a.png").touch()
            (src / "Icons.png").touch()
            (dst / "icons.png").write_bytes(b"existing")
            with self.assertRaises(ValueError):
                publish(src, dst)
            self.assertEqual(list(dst.iterdir()), [dst / "icons.png"])
            self.assertEqual((dst / "icons.png").read_bytes(), b"existing")

    def test_symlinked_compiler_output_is_rejected_before_publish(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dst = root / "resources"
            dst.mkdir()
            target = root / "loose-icon.png"
            target.touch()
            icons = {}
            for key, names in [("CFBundleIcons", ["AppIcon60x60"]),
                               ("CFBundleIcons~ipad", ["AppIcon60x60", "AppIcon76x76"])]:
                icons[key] = {"CFBundlePrimaryIcon": {"CFBundleIconName": "AppIcon",
                                                      "CFBundleIconFiles": names}}

            def fake_actool(argv, *, check):
                stage = argv[argv.index("--compile") + 1]
                partial = argv[argv.index("--output-partial-info-plist") + 1]
                partial.write_bytes(plistlib.dumps(icons))
                (stage / "Assets.car").write_bytes(b"BOMStore")
                (stage / "AppIcon76x76@2x~ipad.png").touch()
                (stage / "AppIcon60x60@2x.png").symlink_to(target)

            with (mock.patch("catalog_resources.verify_inputs"),
                  mock.patch("catalog_resources.subprocess.run", side_effect=fake_actool),
                  mock.patch.dict(os.environ, ACTOOL="/fake/actool", IOS_MIN="16.0")):
                with self.assertRaisesRegex(ValueError, r"regular file.*AppIcon60x60@2x\.png"):
                    compile_resources("parlor", root, dst, {})
            self.assertEqual(list(dst.iterdir()), [])

    def test_malformed_catalog(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copytree(Path(os.environ["APP_CHECKOUTS"], "parlor", APPS["parlor"][0]),
                            root, dirs_exist_ok=True)
            verify_inputs("parlor", root)
            manifest = root / "Assets.xcassets/AppIcon.appiconset/Contents.json"
            manifest.write_text('{"images":[')
            with self.assertRaisesRegex(ValueError, "Contents.json"):
                verify_inputs("parlor", root)

    def test_pinned_app_outputs(self):
        for app, (rel, minimum) in APPS.items():
            with self.subTest(app=app), tempfile.TemporaryDirectory() as tmp:
                checkout = Path(os.environ["APP_CHECKOUTS"], app)
                root = Path(tmp)
                src = root / rel
                shutil.copytree(checkout / rel, src)
                if app == "kirabot":
                    shutil.copy(checkout / "app/ios/project.yml", src.parent)
                work = root / ".option-a"
                work.mkdir()
                subprocess.run([sys.executable, HERE / "native-resources.py"], cwd=root,
                               env={**os.environ, "APP": app, "IOS_MIN": minimum}, check=True)
                bundle = work / "resources"
                info = plistlib.loads((work / "Info.plist").read_bytes())
                # Exercise the standalone Linux resource tools in this SDK-free workflow.
                bundle.mkdir(exist_ok=True)
                with mock.patch.dict(os.environ, IOS_MIN=minimum):
                    info = compile_resources(app, src, bundle, info)
                if app == "nativecmpkit":
                    self.assertEqual(list(bundle.iterdir()), [])
                    self.assertNotIn("CFBundleIcons", info)
                    self.assertEqual(info["UILaunchScreen"], {})
                    continue
                self.assertNotIn("NSAccentColorName", info)
                for key, names in [("CFBundleIcons", ["AppIcon60x60"]),
                                   ("CFBundleIcons~ipad", ["AppIcon60x60", "AppIcon76x76"])]:
                    self.assertEqual(info[key]["CFBundlePrimaryIcon"],
                                     {"CFBundleIconFiles": names, "CFBundleIconName": "AppIcon"})
                for file, size in [("AppIcon60x60@2x.png", 120), ("AppIcon76x76@2x~ipad.png", 152)]:
                    with Image.open(bundle / file) as im:
                        im.load()
                        self.assertEqual((im.format, im.size), ("PNG", (size, size)))
                        self.assertGreater(len(set(im.convert("RGB").getdata())), 1)
                data = (bundle / "Assets.car").read_bytes()
                self.assertEqual(data[:8], b"BOMStore")
                facets, rows = read_car(data)
                catalog = src / "Assets.xcassets"
                for path in catalog.glob("*set/Contents.json"):
                    if app == "passvault" and path.parent.name == "LaunchLogo.imageset":
                        continue  # Verified below by logical name, independent of CSI filenames.
                    for entry in json.loads(path.read_bytes()).get("images", []):
                        if name := entry.get("filename"):
                            appearance = entry.get("appearances", [{}])[0].get("value")
                            code = {None: 0, "dark": 1, "tinted": 10}[appearance]
                            matching = [t for n, t, _ in rows if n == name and t[CAR_APPEARANCE] == code]
                            self.assertTrue(matching, (name, appearance))
                            if path.parent.suffix == ".appiconset":
                                self.assertGreaterEqual(len({t[15] for t in matching}), 2)
                if app == "passvault":
                    self.assertEqual(info["UILaunchStoryboardName"], "PassVaultLaunchScreen")
                    story = bundle / "PassVaultLaunchScreen.storyboardc"
                    controller = "UIViewController-launch-controller"
                    view = "launch-controller-view-launch-view"
                    manifest = plistlib.loads((story / "Info.plist").read_bytes())
                    self.assertEqual(manifest["UIStoryboardDesignatedEntryPointIdentifier"], controller)
                    self.assertEqual(manifest["UIViewControllerIdentifiersToNibNames"][controller], controller)
                    controller_nib = NibArchive((story / (controller + ".nib")).read_bytes())
                    [controller_fields] = [dict(fields) for cls, fields in controller_nib.objects
                                           if cls == "UIClassSwapper"]
                    self.assertEqual(controller_nib.string(controller_fields["UINibName"]), view)
                    nib = NibArchive((story / (view + ".nib")).read_bytes())
                    logo, background = self.assert_passvault_view(nib)
                    self.assertNotEqual(facets[logo], facets[background])
                    for code, rgb in [(0, (.972, .987, .988)), (1, (0., .167, .213))]:
                        with self.subTest(appearance=code):
                            # Both keys must exist even if the underlying logo PNGs are identical.
                            self.assertTrue(any(t[CAR_IDENTIFIER] == facets[logo] and t[CAR_APPEARANCE] == code
                                                and struct.unpack_from("<II", csi, 12) == (1024, 1024)
                                                for _, t, csi in rows), (logo, code))
                            samples = [struct.unpack_from("<4d", csi, len(csi) - 32)
                                       for _, t, csi in rows
                                       if t[CAR_IDENTIFIER] == facets[background] and t[CAR_APPEARANCE] == code
                                       and csi[-48:-44] == b"RLOC"]
                            self.assertTrue(any(max(abs(x-y) for x, y in zip(sample, (*rgb, 1.))) < 1e-6
                                                for sample in samples), (background, code))
                    ent = plistlib.loads((work / "simulator.entitlements").read_bytes())
                    self.assertEqual(ent["keychain-access-groups"], [ent["application-identifier"]])
                if app == "parlor":
                    for locale in ["en", "ar"]:
                        localized = plistlib.loads((bundle / (locale + ".lproj/InfoPlist.strings")).read_bytes())
                        self.assertEqual(localized["CFBundleDisplayName"], "Parlor Debug")
                        self.assertIn(localized["NSLocalNetworkUsageDescription"],
                                      (src / (locale + ".lproj/InfoPlist.strings")).read_text())
                    ent = plistlib.loads((work / "simulator.entitlements").read_bytes())
                    self.assertEqual(ent["keychain-access-groups"], [ent["application-identifier"]])

    def assert_passvault_view(self, nib):
        top = nib.fields(NibRef(0), "NSObject")["UINibTopLevelObjectsKey"]
        [root] = [ref for ref in nib.items(top) if nib.objects[ref.index][0] == "UIView"]
        root_fields = nib.fields(root, "UIView")
        [image] = nib.items(root_fields["UISubviews"])
        image_fields = nib.fields(image, "UIImageView")
        self.assertIs(type(image_fields["UIContentMode"]), int)
        self.assertEqual(image_fields["UIContentMode"], 1)  # scaleAspectFit

        def constraints(fields):
            for ref in nib.items(fields["UIViewAutolayoutConstraints"]):
                constraint = nib.fields(ref, "NSLayoutConstraint")
                self.assertEqual(constraint["NSFirstItem"], image)
                self.assertEqual(constraint.get("NSRelation", 0), 0)  # equal
                self.assertEqual(constraint.get("NSMultiplier", 1), 1)
                first = constraint.get("NSFirstAttributeV2")
                second = constraint.get("NSSecondAttributeV2")
                constant = constraint.get("NSConstantV2", 0)
                self.assertEqual(constraint.get("NSFirstAttribute"), first)
                self.assertEqual(constraint.get("NSSecondAttribute"), second)
                self.assertEqual(constraint.get("NSConstant", 0), constant)
                yield first, constraint.get("NSSecondItem"), second, constant

        # The attribute numbers are the NIBArchive values from x86sim's xib.rs.
        self.assertCountEqual(constraints(image_fields),
                              [(7, None, None, 240), (8, None, None, 240)])  # width, height
        self.assertCountEqual(constraints(root_fields),
                              [(9, root, 9, 0), (10, root, 10, 0)])  # centerX, centerY

        image_resource = nib.fields(image_fields["UIImage"], "UIImageNibPlaceholder")
        color_resource = nib.fields(root_fields["UIBackgroundColor"], "UIColor")
        logo = nib.string(image_resource["UIResourceName"])
        background = nib.string(color_resource["UIDynamicCatalogName"])
        self.assertEqual((logo, background), ("LaunchLogo", "LaunchBackground"))
        return logo, background


if __name__ == "__main__":
    unittest.main()
