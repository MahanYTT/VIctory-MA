// Wrapper translation unit for D3D12MemAlloc.cpp that replaces std::mutex
// (D3D12MA_MUTEX) with a native Win32 SRWLOCK on Windows.
//
// Why: when standalone victory.exe sits directly inside an unpacked title
// folder, the folder's older OneCore msvcp140.dll sits beside victory.exe.
// VS 2022 17.10+'s constexpr std::mutex zero-initializes its internal pointer
// and expects System32's newer msvcp140.dll (>= 14.40), causing an immediate
// 0xc0000005 null dereference in _Mtx_lock on the older title-bundled DLL.
// Using SRWLOCK removes MSVCP140.dll from victory.exe's PE import table
// completely while keeping upstream D3D12MemAlloc.{h,cpp} untouched.

#ifndef _DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR
#define _DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR 1
#endif

#ifdef _WIN32
#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>

namespace victory_d3d12ma {
class Win32Mutex {
public:
    constexpr Win32Mutex() noexcept : m_Lock(SRWLOCK_INIT) {}
    void Lock() noexcept { AcquireSRWLockExclusive(&m_Lock); }
    void Unlock() noexcept { ReleaseSRWLockExclusive(&m_Lock); }

private:
    SRWLOCK m_Lock;
};
} // namespace victory_d3d12ma

#define D3D12MA_MUTEX ::victory_d3d12ma::Win32Mutex
#endif

#include "D3D12MemAlloc.cpp"
