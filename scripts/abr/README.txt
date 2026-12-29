Sunshine v2026.914.233613, commit 63d35f702ee9e362e43263742981836ec0710384
https://github.com/LizardByte/Sunshine/tree/63d35f702ee9e362e43263742981836ec0710384
Modified for LANStream 2026-12-29. GPL v3. Local changes in sunshine.patch.
Build with upstream Windows UCRT64 dependencies plus libatomic.
git apply sunshine.patch
cmake -G Ninja -S . -B build -DCMAKE_BUILD_TYPE=Release -DSUNSHINE_ASSETS_DIR=assets -DBUILD_DOCS=OFF -DBUILD_TESTS=OFF -DSUNSHINE_ENABLE_TRAY=OFF -DCMAKE_CXX_FLAGS_RELEASE="-O2 -DNDEBUG"
ninja -C build -j5 sunshine
strip -o sunshine.exe build/sunshine.exe
g++ -std=c++20 -iquote src test.cpp -o test.exe
LANSTREAM_ABR=1 enables per-session adaptation for LANStream (12-30 percent per-stream FEC, initially 20 percent).
