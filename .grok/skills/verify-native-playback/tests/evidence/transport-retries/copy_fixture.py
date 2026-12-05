#!/usr/bin/env python3
"""Copy only status records and terminal stream structure from saved Sol evidence."""
import json
from pathlib import Path

SKILL = Path(__file__).resolve().parents[3]
SOURCE = Path('/Users/palanisd/k5s6-verification-evidence/PR36-4adb4a24-final-20261205T162930Z/live/20261205T163728.699859Z-PR36-4adb4a24-final/redteam/k5s6-smoke-sol/wire')
DEST = SKILL / 'tests/fixtures/pr36-sol-transport'


def main():
    DEST.mkdir(parents=True, exist_ok=True)
    for index in range(2, 15):
        name = f'resp-{index:03}.jsonl'
        rows = [json.loads(line) for line in (SOURCE / name).read_text().splitlines()]
        skeleton = [{'status': rows[0]['status']}]
        if index == 14:
            for row in rows[1:]:
                frame = row.get('frame', '')
                if not frame.startswith('data: ') or frame[6:].strip() == '[DONE]':
                    continue
                event = json.loads(frame[6:])
                if event.get('type') == 'response.completed':
                    skeleton.append({'frame_index': row['frame_index'], 'frame': 'data: ' + json.dumps({
                        'type': event['type'], 'response': {'status': event['response']['status']}})})
            assert len(skeleton) == 2
        (DEST / name).write_text('\n'.join(json.dumps(row) for row in skeleton) + '\n')


if __name__ == '__main__':
    main()
