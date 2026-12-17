//
// Copyright 2026 The ANGLE Project Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//

// system_utils_silica.cpp: what ANGLE's shader translator asks of Silica.
//
// A program on Silica is given directories by name and is not itself a file
// in one, so there is no path to the program and no directory everyone may
// put temporary files in.

#include "system_utils.h"

#include <dlfcn.h>
#include <stdlib.h>
#include <unistd.h>

namespace angle
{
std::string GetExecutablePath()
{
    return "";
}

const char *GetExecutableExtension()
{
    return "";
}

const char *GetSharedLibraryExtension()
{
    return "so";
}

std::string GetRootDirectory()
{
    return "/";
}

char GetPathSeparator()
{
    return '/';
}

const char *GetPathSeparatorForEnvironmentVar()
{
    return ":";
}

Optional<std::string> GetTempDirectory()
{
    return Optional<std::string>::Invalid();
}

Optional<std::string> CreateTemporaryFileInDirectory(const std::string &directory)
{
    std::string name = directory + "/angle.XXXXXX";
    int fd           = mkstemp(name.data());
    if (fd == -1)
    {
        return Optional<std::string>::Invalid();
    }
    close(fd);
    return name;
}

bool SetEnvironmentVar(const char *variableName, const char *value)
{
    return setenv(variableName, value, 1) == 0;
}

bool UnsetEnvironmentVar(const char *variableName)
{
    return unsetenv(variableName) == 0;
}

std::string GetEnvironmentVar(const char *variableName)
{
    const char *value = getenv(variableName);
    return value == nullptr ? std::string() : std::string(value);
}

// Libraries are the program's own, found by name.
void *OpenSystemLibraryWithExtensionAndGetError(const char *libraryName,
                                                SearchType searchType,
                                                std::string *errorOut)
{
    void *library =
        dlopen(libraryName, searchType == SearchType::AlreadyLoaded ? RTLD_NOLOAD : RTLD_NOW);
    if (errorOut)
    {
        *errorOut = library ? libraryName : dlerror();
    }
    return library;
}

void *GetLibrarySymbol(void *libraryHandle, const char *symbolName)
{
    return libraryHandle ? dlsym(libraryHandle, symbolName) : nullptr;
}

void CloseSystemLibrary(void *libraryHandle)
{
    if (libraryHandle)
    {
        dlclose(libraryHandle);
    }
}

bool IsDebuggerAttached()
{
    return false;
}

void BreakDebugger()
{
    abort();
}
}  // namespace angle
