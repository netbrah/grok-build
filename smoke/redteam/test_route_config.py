"""Offline checks for live config → per-model wiretap routes."""
import json
from pathlib import Path
import tempfile
import tomllib
import unittest

if __package__:
    from . import run
else:
    import run


class RouteConfigTest(unittest.TestCase):
    def home(self, config, patch=None):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        live = Path(tmp.name)
        (live / "config.toml").write_text(config)
        (live / "proxy-auth-stub.sh").touch()
        (live / "models_cache.json").write_text('{"models": ["test"]}')
        return run.HermeticHome(live / "case", live, patch or {}, 59001)

    def test_commented_tables_keep_credentials_with_their_own_origins(self):
        home = self.home("""
            [model.one]
            env_key = "FIRST_KEY"
            base_url = "https://first.invalid/v1"
            [model.'two.v2'] # secondary
            base_url = "https://second.invalid/v1"
            "model" = 'second' # wire ID
            ["model"."two.v2".env_http_headers] # overrides env_key
            'X-Api-Key' = "SECOND_KEY"
        """)
        routes, causes = home.route_map([], [])
        self.assertEqual(causes, [])
        self.assertEqual(
            {name: (r["origin"], r["credential_variable"], r["credential_header"])
             for name, r in routes.items()},
            {"one": ("https://first.invalid", "FIRST_KEY", "authorization"),
             "second": ("https://second.invalid", "SECOND_KEY", "x-api-key")})

    def test_backend_uses_the_same_table_boundaries(self):
        config = """[model.one]
api_backend = "messages"
[model.two] # secondary
"api_backend" = "chat_completions"
"""
        self.assertEqual(run.api_backend_for_model(config, "one"), "messages")
        self.assertEqual(run.api_backend_for_model(config, "two"), "chat_completions")

    def test_native_gemini_stream_counts_against_call_budget(self):
        with tempfile.TemporaryDirectory() as capture:
            path = "/v1beta/models/flash:streamGenerateContent?alt=sse"
            (Path(capture) / "req-001.json").write_text(json.dumps(
                {"method": "POST", "path": path, "body": {"contents": []}}))
            self.assertEqual(run.count_wire_model_calls(capture), 1)

    def test_defaults_never_come_from_another_model(self):
        home = self.home("""[model.one]
base_url = "https://first.invalid/v1"
[model.two]
env_key = "SECOND_KEY"
""")
        self.assertEqual(home.route_map(["two"], [])[0]["two"]["origin"],
                         run.DEFAULT_UPSTREAM)

    def test_patch_cannot_cross_a_commented_table_boundary(self):
        home = self.home("""[model.one]
env_key = "FIRST_KEY"
[model.'two.v2'] # secondary
base_url = "https://second.invalid/v1"
'env_key' = "SECOND_KEY"
""", {"model/one/base_url": "https://first.invalid/v1",
      "model/two.v2/env_key": "UPDATED_KEY"})
        models = tomllib.loads(home.route_cfg)["model"]
        self.assertEqual(models["one"]["base_url"], "https://first.invalid/v1")
        self.assertEqual(models["two.v2"]["base_url"], "https://second.invalid/v1")
        self.assertEqual(models["two.v2"]["env_key"], "UPDATED_KEY")

    def test_patch_after_final_comment_is_not_part_of_the_comment(self):
        home = self.home("[features]\n[model.one] # no final newline",
                         {"model/one/env_key": "FIRST_KEY"})
        self.assertEqual(home.route_map([], [])[0]["one"]["credential_variable"],
                         "FIRST_KEY")

    def test_native_auth_schemes(self):
        for scheme, header in (("x_api_key", "x-api-key"),
                               ("x_goog_api_key", "x-goog-api-key"),
                               ("bearer", "authorization")):
            with self.subTest(scheme=scheme):
                rows = run.derive_row_routes(
                    f'[model.test]\nenv_key = "TEST_KEY"\nauth_scheme = "{scheme}"',
                    "https://example.invalid")
                self.assertEqual(rows[0]["credential_header"], header)

    def test_malformed_or_ambiguous_config_never_supplies_a_route(self):
        for bad in ('env_key = "SECRET"\nenv_key = "OTHER"',
                    'env_http_headers = {Authorization="SECRET", X-Api-Key="OTHER"}',
                    'base_url = "https://SECRET@host.invalid/v1"',
                    'model = 123', 'auth_scheme = "SECRET"',
                    'env_key = ["SECRET", "OTHER"]'):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError) as error:
                    run.derive_row_routes("[model.test]\n" + bad, run.DEFAULT_UPSTREAM)
                self.assertNotIn("SECRET", str(error.exception))

    def test_loopback_and_cache_keep_each_version_path_once(self):
        home = self.home("""
            [endpoints] # inherited
            'models_base_url' = 'https://catalog.invalid/proxy/v2' # catalog
            [model.catalog]
            [model.gemini]
            "base_url" = 'https://google.invalid/v1beta' # native
            [model.chat]
            base_url = "https://chat.invalid/v1"
        """)
        routes, _ = home.route_map([], [])
        self.assertEqual(routes["catalog"]["origin"], "https://catalog.invalid")
        self.assertEqual(routes["gemini"]["origin"], "https://google.invalid")
        loopback = "http://127.0.0.1:59001"
        cfg = tomllib.loads(run.read_live_config(home.home))
        self.assertEqual(cfg["endpoints"]["models_base_url"], loopback + "/proxy/v2")
        self.assertEqual(cfg["model"]["gemini"]["base_url"], loopback + "/v1beta")
        self.assertEqual(cfg["model"]["chat"]["base_url"], loopback + "/v1")
        cache = json.loads((Path(home.home) / "models_cache.json").read_text())
        self.assertEqual(cache["origin"], loopback + "/proxy/v2/models")


if __name__ == "__main__":
    unittest.main()
