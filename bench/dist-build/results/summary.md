| method | A median s | B median s | A runs s | B runs s | dependency `Compiling` lines in B | tests passed / failed (B) |
|---|---|---|---|---|---|---|
| builder | 182.1 | 186.0 | 175, 182, 195 | 180, 186, 186 | 297, 297, 297 | 91 / 0 |
| crane | 226.5 | 44.2 | 227, 246, 210 | 44, 44, 43 | 0, 0, 0 | 91 / 0 |
| sccache | 198.5 | 130.4 | 182, 199, 216 | 122, 137, 130 | 297, 297, 297 | 91 / 0 |

| artifact | runs | NAR / dir bytes | zstd -3 bytes |
|---|---|---|---|
| crane deps output | 3 | 270647672, 270647672, 270647672 | 269410028, 269410028, 269410028 |
| sccache dir after A+B | 3 | 300190957, 300190957, 300190957 | 294501491, 296364285, 294536921 |

- sccache-1-b.log: sccache {"build": {"Compile requests executed": 352, "Cache hits": 296, "Cache misses": 52, "Non-cacheable calls": 99}, "check": {"Compile requests executed": 0, "Cache hits": 0, "Cache misses": 0, "Non-cacheable calls": 8}}
- sccache-2-b.log: sccache {"build": {"Compile requests executed": 352, "Cache hits": 296, "Cache misses": 52, "Non-cacheable calls": 99}, "check": {"Compile requests executed": 0, "Cache hits": 0, "Cache misses": 0, "Non-cacheable calls": 8}}
- sccache-3-b.log: sccache {"build": {"Compile requests executed": 352, "Cache hits": 296, "Cache misses": 52, "Non-cacheable calls": 99}, "check": {"Compile requests executed": 0, "Cache hits": 0, "Cache misses": 0, "Non-cacheable calls": 8}}
