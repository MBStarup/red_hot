#version 450

layout(set = 0, binding = 0) uniform DrawUniform {
    float _dummy;
} draw_uniform;

layout(set = 1, binding = 0) uniform StageUniform {
    mat4 view;
    mat4 proj;
} stage_uniform;

layout(set = 2, binding = 0) uniform ObjectUniform {
    mat4 model;
    mat4[SKELETON_SIZE] skeleton;
} object_uniform;

layout(location = 0) in vec4 in_position;
layout(location = 1) in vec4 in_normal;
layout(location = 2) in vec4 in_color;
layout(location = 3) in uint[BONES_PER_VERT] bones;
layout(location = 3 + BONES_PER_VERT) in float[BONES_PER_VERT] bone_weights;

out gl_PerVertex {
    vec4 gl_Position;
    float gl_PointSize;
    float gl_ClipDistance[];
};
out layout(location = 0) vec4 color;

void main() {
    //. Skinned exactly like in main.vert, so the shadow follows the animated pose
    vec4 position = vec4(0);
    for (int i = 0; i < BONES_PER_VERT; ++i) {
        position += (in_position * object_uniform.skeleton[bones[i]]) * bone_weights[i];
    }

    gl_Position = position * object_uniform.model * stage_uniform.view * stage_uniform.proj;
}
