# oneVR: a shader includes rte.glsl twice, which glslang 1.4.370 rejects.
# Drop this once whisper-rs-sys has a ggml whose copy_to_quant.comp doesn't.
set(rte "${CMAKE_SOURCE_DIR}/ggml/src/ggml-vulkan/vulkan-shaders/rte.glsl")
if(EXISTS "${rte}")
    file(READ "${rte}" source)
    if(NOT source MATCHES "RTE_GLSL")
        file(WRITE "${rte}" "#ifndef RTE_GLSL\n#define RTE_GLSL\n${source}\n#endif\n")
    endif()
endif()
