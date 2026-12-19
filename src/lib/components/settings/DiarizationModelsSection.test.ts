// @vitest-environment jsdom
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import DiarizationModelsSection from './DiarizationModelsSection.svelte';
import type { DownloadableModel } from '../../api/models';

const makeCommunity1 = (downloaded: boolean): DownloadableModel[] => [
  {
    id: 'community1-segmentation',
    filename: 'segmentation_model.onnx',
    size_bytes: 5_916_337,
    download_url: 'https://example.invalid/seg',
    description: 'Pyannote community-1 segmentation',
    downloaded,
    category: 'pyannote-community1',
  },
  {
    id: 'community1-embedding',
    filename: 'embedding_model.onnx',
    size_bytes: 26_548_751,
    download_url: 'https://example.invalid/emb',
    description: 'WeSpeaker ResNet34-LM embedding',
    downloaded,
    category: 'pyannote-community1',
  },
  {
    id: 'community1-plda',
    filename: 'plda.npz',
    size_bytes: 133_852,
    download_url: 'https://example.invalid/plda',
    description: 'PLDA parameters',
    downloaded,
    category: 'pyannote-community1',
  },
  {
    id: 'community1-xvec-transform',
    filename: 'xvec_transform.npz',
    size_bytes: 134_376,
    download_url: 'https://example.invalid/xvec',
    description: 'X-vector transform',
    downloaded,
    category: 'pyannote-community1',
  },
];

const makeLegacy = (downloaded: boolean): DownloadableModel[] => [
  {
    id: 'pyannote-segmentation-3.0',
    filename: 'segmentation-3.0.onnx',
    size_bytes: 5_983_836,
    download_url: 'https://example.invalid/legacy-seg',
    description: 'Pyannote segmentation 3.0',
    downloaded,
    category: 'pyannote',
  },
  {
    id: 'pyannote-wespeaker-cam',
    filename: 'wespeaker_en_voxceleb_CAM++.onnx',
    size_bytes: 29_292_684,
    download_url: 'https://example.invalid/legacy-cam',
    description: 'WeSpeaker CAM++',
    downloaded,
    category: 'pyannote',
  },
];

const formatBytes = (bytes: number) => `${Math.round(bytes / 1_048_576)} MB`;

describe('DiarizationModelsSection', () => {
  afterEach(cleanup);

  it('shows Community-1 (VBx) active badge when all community1 models are downloaded', () => {
    render(DiarizationModelsSection, {
      pyannoteModels: [...makeCommunity1(true), ...makeLegacy(false)],
      downloadingModels: new Set<string>(),
      downloadProgress: {},
      onDownload: vi.fn(async () => {}),
      onDelete: vi.fn(async () => {}),
      formatBytes,
    });

    expect(screen.getByTestId('diarization-engine-badge').textContent?.trim()).toBe('Community-1 (VBx)');
    expect(screen.queryByRole('button', { name: 'Download Community-1 Pack' })).toBeNull();
    expect(screen.getByText(/derived from pyannote\/speaker-diarization-community-1.*CC-BY-4\.0/i)).toBeTruthy();

    // Legacy models live inside a collapsed disclosure by default
    const legacy = screen.getByTestId('legacy-pyannote-section') as HTMLDetailsElement;
    expect(legacy.open).toBe(false);
  });

  it('prefers Community-1 (VBx) badge when both Community-1 and legacy models are downloaded', () => {
    render(DiarizationModelsSection, {
      pyannoteModels: [...makeCommunity1(true), ...makeLegacy(true)],
      downloadingModels: new Set<string>(),
      downloadProgress: {},
      onDownload: vi.fn(async () => {}),
      onDelete: vi.fn(async () => {}),
      formatBytes,
    });

    expect(screen.getByTestId('diarization-engine-badge').textContent?.trim()).toBe('Community-1 (VBx)');
    expect(screen.getByText(/superseded by Community-1/)).toBeTruthy();
  });

  it('shows Pyannote 3.0 (Legacy) badge when only legacy models are downloaded', () => {
    render(DiarizationModelsSection, {
      pyannoteModels: [...makeCommunity1(false), ...makeLegacy(true)],
      downloadingModels: new Set<string>(),
      downloadProgress: {},
      onDownload: vi.fn(async () => {}),
      onDelete: vi.fn(async () => {}),
      formatBytes,
    });

    expect(screen.getByTestId('diarization-engine-badge').textContent?.trim()).toBe('Pyannote 3.0 (Legacy)');
    expect(screen.getByRole('button', { name: 'Download Community-1 Pack' })).toBeTruthy();
    expect(screen.getByText(/active fallback/)).toBeTruthy();
  });

  it('shows Not installed badge when neither pack is complete', () => {
    const partialCommunity1 = makeCommunity1(false);
    partialCommunity1[0].downloaded = true;

    render(DiarizationModelsSection, {
      pyannoteModels: [...partialCommunity1, ...makeLegacy(false)],
      downloadingModels: new Set<string>(),
      downloadProgress: {},
      onDownload: vi.fn(async () => {}),
      onDelete: vi.fn(async () => {}),
      formatBytes,
    });

    expect(screen.getByTestId('diarization-engine-badge').textContent?.trim()).toBe('Not installed');
  });

  it('triggers sequential download for missing Community-1 models when onDownloadPack is omitted', async () => {
    const order: string[] = [];
    const onDownload = vi.fn(async (id: string) => {
      order.push(id);
    });
    const community1 = makeCommunity1(false);
    community1[0].downloaded = true;

    render(DiarizationModelsSection, {
      pyannoteModels: [...community1, ...makeLegacy(false)],
      downloadingModels: new Set<string>(),
      downloadProgress: {},
      onDownload,
      onDelete: vi.fn(async () => {}),
      formatBytes,
    });

    await fireEvent.click(screen.getByRole('button', { name: 'Download Community-1 Pack' }));
    await waitFor(() => expect(order).toHaveLength(3));
    expect(order).toEqual([
      'community1-embedding',
      'community1-plda',
      'community1-xvec-transform',
    ]);
  });
});
