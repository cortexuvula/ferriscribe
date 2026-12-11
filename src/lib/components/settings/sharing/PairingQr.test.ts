// @vitest-environment jsdom
import { render, waitFor, cleanup } from '@testing-library/svelte';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import PairingQr from './PairingQr.svelte';
import QRCode from 'qrcode';

vi.mock('qrcode', () => ({
  default: {
    toCanvas: vi.fn(),
  },
}));

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(cleanup);

describe('PairingQr scannable framing & explicit high-contrast QR options', () => {
  it('locks black-on-white QR colors and quiet-zone margin inside a framed wrapper', async () => {
    const payload = 'ferriscribe://pair?host=100.64.0.1&code=123456';
    const { container } = render(PairingQr, { props: { payload } });

    const frame = container.querySelector('.qr-frame');
    const canvas = container.querySelector('.qr-frame canvas');
    expect(frame).toBeTruthy();
    expect(canvas).toBeTruthy();

    await waitFor(() => expect(QRCode.toCanvas).toHaveBeenCalledTimes(1));
    expect(QRCode.toCanvas).toHaveBeenCalledWith(canvas, payload, {
      width: 240,
      margin: 4,
      color: { dark: '#000000', light: '#ffffff' },
    });
  });
});
