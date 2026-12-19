import type { DownloadableModel } from '../api/models';

export type DiarizationEngineStatus = 'community-1' | 'pyannote-3.0' | 'none';

export interface DiarizationModelPartition {
  community1: DownloadableModel[];
  legacy: DownloadableModel[];
  community1Ready: boolean;
  legacyReady: boolean;
  supported: boolean;
  activeEngine: DiarizationEngineStatus;
}

/** True when a diarization catalog entry belongs to the pyannote/community-1 pack. */
export function isCommunity1Model(model: Pick<DownloadableModel, 'id' | 'category'>): boolean {
  return model.category === 'pyannote-community1' || model.id.startsWith('community1-');
}

/** Partition diarization models into Community-1 (VBx) and legacy Pyannote 3.0
 *  packs, deriving readiness and active-engine selection identically to the
 *  backend's `diarize_best_available` / `supports_diarization`. */
export function partitionDiarizationModels(models: DownloadableModel[]): DiarizationModelPartition {
  const community1 = models.filter(isCommunity1Model);
  const legacy = models.filter((m) => !isCommunity1Model(m));
  const community1Ready = community1.length > 0 && community1.every((m) => m.downloaded);
  const legacyReady = legacy.length > 0 && legacy.every((m) => m.downloaded);
  const activeEngine: DiarizationEngineStatus = community1Ready
    ? 'community-1'
    : legacyReady
      ? 'pyannote-3.0'
      : 'none';
  return {
    community1,
    legacy,
    community1Ready,
    legacyReady,
    supported: community1Ready || legacyReady,
    activeEngine,
  };
}
