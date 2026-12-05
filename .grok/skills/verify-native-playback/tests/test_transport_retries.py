#!/usr/bin/env python3
import json
from pathlib import Path
import shutil
import tempfile
import unittest

from test_trace import SKILL, v
from trace_adapter import adapt_case, outer_index


class TransportRetries(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.case = self.root / 'redteam/sol'
        self.wire = self.case / 'wire'
        shutil.copytree(SKILL / 'tests/fixtures/pr36-sol-transport', self.wire)
        (self.case / 'session').mkdir()
        (self.case / 'session/chat_history.jsonl').write_text('{"type":"user"}\n')
        (self.case / 'effective-config.toml').write_text('[model.sol]\nsupports_search_tool = false\n')
        for index in range(2, 15):
            self.request(index)
        self.longMessage = False

    def tearDown(self):
        self.temp.cleanup()

    def request(self, index, model='sol', title=False):
        request = {'n': index, 'method': 'POST', 'path': '/v1/responses', 'body': {
            'model': model, 'tools': [{'name': 'session_title' if title else 'probe'}], 'input': []}}
        (self.wire / f'req-{index:03}.json').write_text(json.dumps(request))

    def trace(self):
        outer = self.root / 'wire'
        outer.mkdir(exist_ok=True)
        request = json.loads((self.wire / 'req-014.json').read_text())
        request['target_origin'] = 'https://llm-proxy-api.ai.eng.netapp.com'
        (outer / 'req-001.json').write_text(json.dumps(request))
        rows = [json.loads(line) for line in (self.wire / 'resp-014.jsonl').read_text().splitlines()]
        (outer / 'req-001.receipt.json').write_text(json.dumps({'status': rows[0]['status'], 'complete': True}))
        (outer / 'req-001.response').write_text(''.join(
            row.get('frame', '') + ('\n\n' if 'frame_index' in row else '') for row in rows[1:]))
        for index in range(2, 14):
            (outer / f'req-{index:03}.json').write_text(json.dumps(request))
            (outer / f'req-{index:03}.receipt.json').write_text('{"status":502,"complete":true}')
            (outer / f'req-{index:03}.response').write_text('{"error":"transport failure"}')
        return adapt_case(self.case, self.root, outer_index(self.root))

    def test_sol_retries_are_visible_without_model_turns(self):
        trace = self.trace()
        self.assertEqual(v.trace_verdict(trace)['verdict'], v.VERIFIED)
        self.assertEqual(len(trace['steps']), 1)
        self.assertEqual(trace['incomplete'], [])
        retries = {'count': 12, 'status_counts': {'502': 12}, 'request_indices': list(range(2, 14))}
        self.assertEqual(trace['transport_retries'], retries)
        self.assertEqual(v.trace_verdict(trace)['transport_retries'], retries)
        summary = {'source_commit': 'fixture', 'source_tree': 'fixture', 'effective_config_sha256': 'fixture',
                   'identity': {'binary_sha256': 'fixture', 'version': 'fixture'}}
        (self.root / 'summary.json').write_text(json.dumps(summary))
        (self.root / 'roster.json').write_text('{"cases":[{"id":"sol"}]}')
        check = v.trace_check(self.root)
        self.assertEqual(check['verdict'], v.VERIFIED)
        self.assertEqual(check['transport_retries'], {'sol': retries})

    def test_exhausted_transport_attempts_stay_inconclusive(self):
        (self.wire / 'resp-014.jsonl').write_text('{"status":503}\n')
        trace = self.trace()
        check = v.trace_verdict(trace)
        self.assertEqual(check['verdict'], v.INCONCLUSIVE)
        self.assertIn('all transport attempts failed', check['reason'])
        self.assertEqual(trace['steps'], [])
        self.assertEqual(trace['transport_retries']['status_counts'], {'502': 12, '503': 1})

    def test_failed_different_request_is_not_recovered(self):
        self.request(2, model='other')
        check = v.trace_verdict(self.trace())
        self.assertEqual(check['verdict'], v.INCONCLUSIVE)
        self.assertTrue(any('all transport attempts failed' in reason for reason in check['incomplete']))

    def test_unterminated_success_after_retries_stays_inconclusive(self):
        (self.wire / 'resp-014.jsonl').write_text('{"status":200}\n')
        trace = self.trace()
        self.assertEqual(v.trace_verdict(trace)['verdict'], v.INCONCLUSIVE)
        self.assertEqual(len(trace['steps']), 1)
        self.assertEqual(trace['transport_retries']['count'], 12)

    def test_non_200_success_is_complete(self):
        path = self.wire / 'resp-014.jsonl'
        path.write_text(path.read_text().replace('"status": 200', '"status": 201'))
        trace = self.trace()
        self.assertEqual(trace['steps'][0]['out'], 'ok')
        self.assertEqual(trace['incomplete'], [])
        self.assertEqual(v.trace_verdict(trace)['verdict'], v.NOT_VERIFIED)

    def test_error_sse_is_not_excluded(self):
        path = self.wire / 'resp-014.jsonl'
        path.write_text(path.read_text().replace('"status": 200', '"status": 502'))
        trace = self.trace()
        self.assertEqual(v.trace_verdict(trace)['verdict'], v.NOT_VERIFIED)
        self.assertEqual(len(trace['steps']), 1)
        self.assertEqual(trace['transport_retries']['count'], 12)

    def test_empty_sse_error_is_not_excluded(self):
        (self.wire / 'resp-014.jsonl').write_text(
            '{"status":502}\n' + json.dumps({'frame': 'data: [DONE]\n\n'}) + '\n')
        trace = self.trace()
        self.assertEqual(v.trace_verdict(trace)['verdict'], v.NOT_VERIFIED)
        self.assertEqual(len(trace['steps']), 1)
        self.assertEqual(trace['transport_retries']['count'], 12)

    def test_failed_side_send_is_reported_but_is_not_a_turn(self):
        self.request(2, title=True)
        trace = self.trace()
        self.assertEqual(v.trace_verdict(trace)['verdict'], v.VERIFIED)
        self.assertEqual(trace['transport_retries']['count'], 12)
        self.assertEqual(len(trace['steps']), 1)
