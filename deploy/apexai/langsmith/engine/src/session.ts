import type { PluginSession } from '../vendor/plugins-base/src/plugin/models.js';
import type { TracingEngineSession } from '../vendor/plugins-base/src/tracing/engine/models.js';
import { readSavedCaptureWake } from '../vendor/plugins-base/src/tracing/capture-wake.js';

export function durableCaptureSession(plugin: PluginSession): Pick<TracingEngineSession, 'capture' | 'queueReconstruction'> {
  return {
    async capture(input) {
      try { return await plugin.session.capture(input); }
      catch (error) {
        const saved = await readSavedCaptureWake(error, { store: plugin.store, integration: 'grok',
          sessionId: plugin.sessionId, turnId: input.turnId, eventId: input.eventId,
          runId: input.submission.run.id, destinationFingerprint: plugin.fingerprint });
        if (saved) return saved;
        throw error;
      }
    },
    async queueReconstruction(input) {
      try { return await plugin.session.queueReconstruction(input); }
      catch (error) {
        const saved = await plugin.session.readSavedReconstructionWake(error, input);
        if (saved) return saved;
        throw error;
      }
    },
  };
}
