# oneVR: the Meta Horizon Store takes no permission or required feature that a Quest
# lacks, so its build drops what only other vendors' headsets read.
set(ONEVR_STORE_DROP
    # Magic Leap, Pico, Android XR
    com.magicleap.permission.HAND_TRACKING
    com.picovr.permission.EYE_TRACKING
    com.picovr.permission.FACE_TRACKING
    android.permission.EYE_TRACKING_FINE
    android.permission.FACE_TRACKING
    android.permission.HAND_TRACKING
    android.software.xr.api.openxr
    android.hardware.xr.input.controller
    android.hardware.xr.input.hand_tracking
    android.hardware.xr.input.eye_tracking
    android.window.PROPERTY_XR_ACTIVITY_START_MODE
    android.window.PROPERTY_XR_BOUNDARY_TYPE_RECOMMENDED
    libopenxr.google.so
    pvr.app.type
    pvr.sdk.version
    picovr.software.eye_tracking
    picovr.software.face_tracking
    # HTC
    wave.feature.handtracking
    wave.feature.eyetracking
    wave.feature.lipexpression
    wave.feature.tracker
    com.htc.vr.content.NumDoFHmd
    com.htc.vr.content.NumDoFController
)

function(onevr_store_manifest SOURCE DESTINATION)
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${SOURCE}")
    file(READ "${SOURCE}" manifest)
    foreach(name IN LISTS ONEVR_STORE_DROP)
        string(REPLACE "." "\\." pattern "${name}")
        string(REGEX REPLACE "<[a-z-]+[ \t\r\n]+android:name=\"${pattern}\"[^>]*/>" "" stripped "${manifest}")
        if(stripped STREQUAL manifest)
            message(FATAL_ERROR "${name} is not in ${SOURCE}, update ONEVR_STORE_DROP")
        endif()
        set(manifest "${stripped}")
    endforeach()
    file(WRITE "${DESTINATION}" "${manifest}")
endfunction()
