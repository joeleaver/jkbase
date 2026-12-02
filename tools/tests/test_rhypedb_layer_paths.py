"""The agent's DB env, the bake and the asset fetcher must agree on where the engine's
embedding assets live in the rhypedb layer."""

import re
import unittest

from _load import REPO, TOOLS, load

fx = load("fetch-rhypedb-embed-assets.py")


class LayerPathTests(unittest.TestCase):
    def test_agent_env_points_where_the_bake_installs(self):
        rs = (REPO / "crates/jkbase-agent/src/container_supervisor/managed_db.rs").read_text()
        consts = dict(re.findall(r'const (\w+): &str = "([^"]+)";', rs))
        bake = (TOOLS / "build-base-layer.sh").read_text()
        self.assertEqual(consts["ORT_DYLIB_PATH"], "/opt/rhypedb/lib/libonnxruntime.so")
        self.assertIn(f'"$stage{consts["ORT_DYLIB_PATH"]}"', bake)
        self.assertIn(f'"$stage{consts["EMBED_MODEL_CACHE_DIR"]}"', bake)
        self.assertIn(f'"$RHYPEDB_EMBED_DIR/{fx.ORT_LIB}"', bake)
        self.assertIn(f'"$RHYPEDB_EMBED_DIR/{fx.MODELS}"', bake)



if __name__ == "__main__":
    unittest.main()
