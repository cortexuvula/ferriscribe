import { defineConfig } from 'vitest/config';
import base from '../../vitest.config';
export default defineConfig({ ...base, test: { ...base.test, include: ['scripts/stage17/a2993-unready-bridge.test.ts'] } });
