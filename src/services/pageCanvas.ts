/** For every canvas a page is drawn on. Some graphics cards leave out parts of
 *  letters when they draw a page, so the processor does it, as in PDF.js's own
 *  viewer. */
export const PAGE_CANVAS: CanvasRenderingContext2DSettings = { willReadFrequently: true }
