get_filename_component(_OMP_TOOLS_PREFIX "${CMAKE_CURRENT_LIST_DIR}/../../.." ABSOLUTE)

if(NOT TARGET omp_tools::omp_tools)
  add_library(omp_tools::omp_tools STATIC IMPORTED)
  if(WIN32)
    set(_OMP_TOOLS_LIBRARY "${_OMP_TOOLS_PREFIX}/lib/omp_tools.lib")
    set(_OMP_TOOLS_SYSTEM_LIBS
      ws2_32 userenv bcrypt ntdll advapi32 ole32 oleaut32 uuid
    )
  elseif(APPLE)
    set(_OMP_TOOLS_LIBRARY "${_OMP_TOOLS_PREFIX}/lib/libomp_tools.a")
    find_package(Threads REQUIRED)
    set(_OMP_TOOLS_SYSTEM_LIBS
      Threads::Threads ${CMAKE_DL_LIBS}
      "-framework CoreServices"
      "-framework AppKit"
      "-framework Foundation"
      "-framework CoreFoundation"
      objc proc iconv System c m
    )
  else()
    set(_OMP_TOOLS_LIBRARY "${_OMP_TOOLS_PREFIX}/lib/libomp_tools.a")
    find_package(Threads REQUIRED)
    set(_OMP_TOOLS_SYSTEM_LIBS Threads::Threads ${CMAKE_DL_LIBS} dl rt util m)
  endif()
  if(APPLE)
    set(_OMP_TOOLS_LINK_OPTIONS "-Wl,-dead_strip")
  elseif(MSVC)
    set(_OMP_TOOLS_LINK_OPTIONS "/OPT:REF" "/OPT:ICF")
  else()
    set(_OMP_TOOLS_LINK_OPTIONS "-Wl,--gc-sections")
  endif()
  set_target_properties(omp_tools::omp_tools PROPERTIES
    IMPORTED_LOCATION "${_OMP_TOOLS_LIBRARY}"
    INTERFACE_INCLUDE_DIRECTORIES "${_OMP_TOOLS_PREFIX}/include"
    INTERFACE_LINK_LIBRARIES "${_OMP_TOOLS_SYSTEM_LIBS}"
    INTERFACE_LINK_OPTIONS "${_OMP_TOOLS_LINK_OPTIONS}"
  )
endif()

unset(_OMP_TOOLS_PREFIX)
unset(_OMP_TOOLS_LIBRARY)
unset(_OMP_TOOLS_SYSTEM_LIBS)
unset(_OMP_TOOLS_LINK_OPTIONS)
