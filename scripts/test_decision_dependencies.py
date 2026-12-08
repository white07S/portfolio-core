"""Coverage must fail before cargo-deny is invoked with an incomplete policy."""

import json
import unittest

from check_decision_dependencies import check_direction, pure_members, unique_object


class CoverageTests(unittest.TestCase):
    def setUp(self):
        self.policy = {"pure": ["domain"], "adapters": ["transport"], "tooling": [], "dependents": {}}
        self.metadata = {
            "workspace_members": ["domain-id", "transport-id"],
            "packages": [
                {"id": "domain-id", "name": "domain"},
                {"id": "transport-id", "name": "transport"},
            ],
        }

    def test_selects_only_pure_roots(self):
        self.assertEqual(pure_members(self.policy, self.metadata), [self.metadata["packages"][0]])

    def test_new_member_requires_classification(self):
        self.metadata["workspace_members"].append("new-id")
        self.metadata["packages"].append({"id": "new-id", "name": "new"})
        with self.assertRaisesRegex(ValueError, "unclassified=\\['new'\\]"):
            pure_members(self.policy, self.metadata)

    def test_stale_classification_is_rejected(self):
        self.policy["pure"].append("removed")
        with self.assertRaisesRegex(ValueError, "stale=\\['removed'\\]"):
            pure_members(self.policy, self.metadata)

    def test_duplicate_members_are_rejected(self):
        self.policy["adapters"].append("domain")
        with self.assertRaisesRegex(ValueError, "exactly once"):
            pure_members(self.policy, self.metadata)

    def test_unknown_fields_and_wrong_types_are_rejected(self):
        for policy in [dict(self.policy, extra=[]), dict(self.policy, pure="domain"),
                       dict(self.policy, pure=[False]), []]:
            with self.subTest(policy=policy), self.assertRaises(ValueError):
                pure_members(policy, self.metadata)

    def test_only_listed_crates_may_depend_on_a_restricted_one(self):
        policy = {"pure": ["bus", "node", "engine"], "dependents": {"bus": ["node"]}}

        def member(name, kind=None):
            return {"name": name, "dependencies": [{"name": "bus", "kind": kind}]}

        check_direction(policy, [member("node"), member("engine", "dev")])
        for kind in [None, "build"]:
            with self.subTest(kind=kind), self.assertRaisesRegex(ValueError, "engine must not depend on bus"):
                check_direction(policy, [member("engine", kind)])

    def test_direction_rules_fail_closed(self):
        for rules in [[], {"removed": []}, {"domain": ["transport"]}, {"domain": "domain"}]:
            with self.subTest(rules=rules), self.assertRaises(ValueError):
                check_direction(dict(self.policy, dependents=rules), [])

    def test_duplicate_json_keys_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "duplicate policy key"):
            json.loads('{"pure": [], "pure": []}', object_pairs_hook=unique_object)


if __name__ == "__main__":
    unittest.main()
