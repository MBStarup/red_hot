#version 450

layout(set = 0, binding = 0) uniform DrawUniform {
    float _dummy;
} draw_uniform;

layout(set = 1, binding = 0) uniform RenderStageUniform {
    mat4 view;
    mat4 proj;
    mat4 light_view_proj;
    mat4 light_view_proj2;
    vec4 light_dir;
    vec4 light_dir2;
} stage_uniform;

layout(set = 2, binding = 0) uniform ObjectUniform {
    mat4 model;
    mat4[SKELETON_SIZE] skeleton;
    int is_light;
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
out layout(location = 1) vec4 light_space_pos;
out layout(location = 2) vec4 light_space_pos2;
out layout(location = 3) vec4 world_normal;
out layout(location = 4) vec4 light_dir;
out layout(location = 5) vec4 light_dir2;
out layout(location = 6) float brightness;
out layout(location = 7) float brightness2;
flat out layout(location = 8) int is_light;

vec3 BLACK = vec3(0.0,0.0,0.0);
vec3 RED = vec3(1.0,0.0,0.0);
vec3 YELLOW = vec3(1.0,1.0,0.0);
vec3 GREEN = vec3(0.0,1.0,0.0);
vec3 CYAN = vec3(0.0,1.0,1.0);
vec3 BLUE = vec3(0.0,0.0,1.0);
vec3 MAGENTA = vec3(1.0,0.0,1.0);
vec3 WHITE = vec3(1.0,1.0,1.0);


bool eq_f(float x, float y) {
    return abs(x-y) < 0.0001;
}

void main() {
    color = in_color;

    vec4 in_normal = normalize(in_normal);

    vec4 position = vec4(0);
    vec4 normal = vec4(0);

    for (int i = 0; i < BONES_PER_VERT; ++i) {
        position += (in_position * object_uniform.skeleton[bones[i]]) * bone_weights[i];
        normal += (object_uniform.skeleton[bones[i]] * vec4(in_normal.xyz, 0.0));
    }

    //# Weight paint for target bone
    // int target_bone = 2;
    // float weight = 0.0;
    // for (int i = 0; i < BONES_PER_VERT; ++i) {
    //     if (bones[i] == target_bone) {
    //         weight += bone_weights[i];
    //     }
    // }
    // color = vec4(weight, 0.0, 0.0, 1.0);

    //# weight paint bones 0,1,2 (as red, green blue)
    // float colors[3] = float[3](0.0, 0.0, 0.0);
    // int target_bones[3] = int[3](0, 1, 2);
    // for (int b = 0; b < 3; ++b){
    //     for (int i = 0; i < BONES_PER_VERT; ++i) {
    //         if (bones[i] == target_bones[b]) {
    //             colors[b] += bone_weights[i];
    //         }
    //     }
    // }
    // color = vec4(colors[0], colors[1], colors[2], 1.0);

    //# HAS bones 0,1,2 to colors
    // float colors[3] = float[3](0.0, 0.0, 0.0);
    // int target_bones[3] = int[3](0, 1, 2);
    // for (int b = 0; b < 3; ++b){
    //     for (int i = 0; i < BONES_PER_VERT; ++i) {
    //         if (bones[i] == target_bones[b]) {
    //             colors[b] = 1.0;
    //         }
    //     }
    // }
    // color = vec4(colors[0], colors[1], colors[2], 1.0);

    //# HAS bones 0,1,2 at index 0 to colors
    // float colors[3] = float[3](0.0, 0.0, 0.0);
    // int target_bones[3] = int[3](0, 1, 2);
    // int target_index = 0;
    // for (int b = 0; b < 3; ++b){
        // if (bones[target_index] == target_bones[b]) {
            // colors[b] = 1.0;
        // }
    // }
    // color = vec4(colors[0], colors[1], colors[2], 1.0);

    gl_Position = position * object_uniform.model * stage_uniform.view * stage_uniform.proj;
    light_space_pos = position * object_uniform.model * stage_uniform.light_view_proj;
    light_space_pos2 = position * object_uniform.model * stage_uniform.light_view_proj2;
    world_normal = vec4(normalize((in_normal.xyz * mat3(inverse(transpose(object_uniform.model))))), 0.0);
    light_dir = stage_uniform.light_dir;
    light_dir2 = stage_uniform.light_dir2;
    is_light = object_uniform.is_light;
    // https://stackoverflow.com/a/14197892
    brightness = max(0.1, dot(-stage_uniform.light_dir.xyz, normalize(normalize(in_normal.xyz) * inverse(transpose(mat3(object_uniform.model))))));
    brightness2 = max(0.1, dot(-stage_uniform.light_dir2.xyz, normalize(normalize(in_normal.xyz) * inverse(transpose(mat3(object_uniform.model))))));
}