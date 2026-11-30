import React from 'react';

/**
 * KubeMetal mark: an isometric cube of stacked metal plates with a lit top face.
 * Same geometry as src-tauri/icons/source/kubemetal-icon.svg (the app icon master) —
 * change both together. Colors come from tokens: the tile is `primaryStrong`, the
 * cube is `inverse` via currentColor.
 */
export const BrandMark: React.FC<{ className?: string }> = ({ className = '' }) => (
  <div
    className={`w-8 h-8 rounded-lg bg-primaryStrong text-inverse flex items-center justify-center shadow-sm ${className}`}
    role="img"
    aria-label="KubeMetal"
  >
    <svg viewBox="270 243 484 556" className="w-5 h-5" fill="currentColor" aria-hidden="true">
      <path d="M512 258L728 383L512 508L296 383Z" />
      <path d="M285 409L501 534V646L285 521Z" fillOpacity="0.62" />
      <path d="M285 547L501 672V784L285 659Z" fillOpacity="0.62" />
      <path d="M739 409L523 534V646L739 521Z" fillOpacity="0.86" />
      <path d="M739 547L523 672V784L739 659Z" fillOpacity="0.86" />
    </svg>
  </div>
);
